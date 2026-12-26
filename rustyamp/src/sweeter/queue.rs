//! Plays a queue of tracks, joining each pair with a planned transition.
//!
//! One track is current; at most one more is lined up behind it together
//! with the plan for getting from one to the other. A default [`Plan`]
//! (no overlap) gives a gapless, sample-accurate join.

use std::sync::{Arc, Mutex};

use crate::source::PcmSource;
use crate::sweeter::render::{PlannedTransition, RateFn, Shaper, StretchedSource};
use crate::sweeter::Plan;
use crate::CHANNELS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEvent {
    /// The track's first frame was mixed in.
    Started { id: u64 },
    /// The track became the one to show as playing.
    NowPlaying { id: u64 },
    Ended { id: u64 },
    /// The lined-up track was taken out again because a seek cancelled the
    /// transition it had already started. Line it up again with a fresh
    /// source.
    NextDropped { id: u64 },
    /// Nothing is left to play.
    Idle,
}

/// Tempo functions a deck's stretcher follows: one from the transition that
/// brought the track in, one from the transition taking it out.
#[derive(Default)]
struct Rates {
    incoming: Option<RateFn>,
    outgoing: Option<RateFn>,
}

struct Deck {
    id: u64,
    src: Box<dyn PcmSource>,
    rates: Arc<Mutex<Rates>>,
    /// Frames delivered to the mix since the track started.
    pos: u64,
    /// Frames the track will have delivered when it ends, as far as known.
    total: u64,
    /// Frames the track holds, before any shift from stretching.
    base_total: u64,
    /// The transition that brought this track in, while it still shapes it.
    entry: Option<(PlannedTransition, Shaper)>,
    announced: bool,
    done: bool,
    /// Where it was last sent to, or 0: when that is past the start of the
    /// overlap with the track after it, that one begins equally far in,
    /// whenever it is lined up.
    sought_to: u64,
}

impl Deck {
    fn new(id: u64, src: Box<dyn PcmSource>, total_frames: u64, rate: u32) -> Self {
        let rates: Arc<Mutex<Rates>> = Arc::new(Mutex::new(Rates::default()));
        let shared = rates.clone();
        let rate_fn: RateFn = Box::new(move |secs| {
            // The audio thread must not wait; a brief clash with the control
            // side just means the tempo is re-read 256 frames later.
            let Ok(mut r) = shared.try_lock() else { return 1.0 };
            if let Some(f) = r.outgoing.as_mut() {
                let v = f(secs);
                if v != 1.0 {
                    return v;
                }
            }
            match r.incoming.as_mut() {
                Some(f) => f(secs),
                None => 1.0,
            }
        });
        Self {
            id,
            src: Box::new(StretchedSource::new(src, rate, rate_fn)),
            rates,
            pos: 0,
            total: total_frames,
            base_total: total_frames,
            entry: None,
            announced: false,
            done: false,
            sought_to: 0,
        }
    }

    /// Reads a block and applies the entry transition's shaping.
    fn read(&mut self, out: &mut [f32]) -> usize {
        let got = self.src.read(out);
        if let Some((tr, shaper)) = self.entry.as_mut() {
            shaper.process(tr.incoming_time(self.pos), &mut out[..got * CHANNELS]);
        }
        self.pos += got as u64;
        if got < out.len() / CHANNELS {
            self.done = true;
        }
        got
    }

    /// Forgets the transition that brought this track in.
    fn drop_entry(&mut self) {
        self.entry = None;
        self.total = self.base_total;
        if let Ok(mut r) = self.rates.lock() {
            r.incoming = None;
        }
    }
}

/// A track cut short, fading out over a few milliseconds to avoid a click.
struct Dying {
    deck: Deck,
    left: u32,
    total: u32,
}

pub struct QueueMixer {
    rate: u32,
    current: Option<Deck>,
    /// Shaper applied to the current track on its way out.
    exit: Option<(PlannedTransition, Shaper)>,
    next: Option<Deck>,
    events: Vec<QueueEvent>,
    /// Frames rendered so far, and what that count was when each of
    /// `events` happened (those not yet given one happened just now).
    clock: u64,
    stamps: Vec<u64>,
    scratch: Vec<f32>,
    dying: Option<Dying>,
    paused: bool,
    /// Output gain, ramped to 0 when pausing and back to 1 on resume.
    pause_gain: f32,
    /// Finished decks and transitions waiting to be freed outside `render`.
    retired: Vec<Retired>,
}

/// Something `render` is done with. Freeing it can close files and release
/// large buffers, so that is left to [`QueueMixer::drop_retired`].
#[allow(dead_code)]
enum Retired {
    Deck(Deck),
    Exit((PlannedTransition, Shaper)),
}

/// Events and retired items `render` can hold without allocating.
const EVENT_ROOM: usize = 64;
const RETIRED_ROOM: usize = 8;
/// Frames the mixing scratch buffer is sized for up front.
const SCRATCH_FRAMES: usize = 8192;

/// Length of the fade used when a track is cut short, in seconds.
const CUT_FADE: f64 = 0.05;
/// Length of the fade into and out of pause, in seconds.
const PAUSE_FADE: f64 = 0.02;

/// A join with no overlap and no shaping: it changes no sample.
fn is_bare(tr: &PlannedTransition) -> bool {
    let plan = tr.plan();
    plan.overlap <= 0.0 && !plan.ramps && plan.lifts.is_empty() && tr.lead_frames() == 0
}

impl QueueMixer {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            current: None,
            exit: None,
            next: None,
            events: Vec::with_capacity(EVENT_ROOM),
            clock: 0,
            stamps: Vec::with_capacity(EVENT_ROOM),
            scratch: vec![0.0; SCRATCH_FRAMES * CHANNELS],
            retired: Vec::with_capacity(RETIRED_ROOM),
            dying: None,
            paused: false,
            pause_gain: 1.0,
        }
    }

    /// Replaces whatever is playing with this track.
    pub fn play_now(&mut self, id: u64, src: Box<dyn PcmSource>, total_frames: u64) {
        let mut deck = Deck::new(id, src, total_frames, self.rate);
        deck.announced = true;
        if let Some(old) = self.current.take() {
            self.retire(old);
        }
        self.end_next();
        self.current = Some(deck);
        self.exit = None;
        self.events.push(QueueEvent::Started { id });
        self.events.push(QueueEvent::NowPlaying { id });
    }

    /// Lines up the track to follow the current one. Returns false when
    /// there is no current track or the next one is already audible.
    pub fn set_next(&mut self, id: u64, src: Box<dyn PcmSource>, total_frames: u64, plan: Plan) -> bool {
        if self.next.as_ref().is_some_and(|n| n.pos > 0) {
            return false;
        }
        let Some(current) = self.current.as_mut() else { return false };
        let transition = PlannedTransition::new(plan, self.rate, current.total);
        let mut deck = Deck::new(id, src, total_frames, self.rate);
        if let Ok(mut r) = deck.rates.lock() {
            r.incoming = Some(transition.incoming_rate_fn());
        }
        // A track that came in stretched ends up delivering a different
        // number of frames than it holds.
        let shift = (transition.incoming_shift_seconds() * self.rate as f64).round() as i64;
        deck.total = (deck.total as i64 + shift).max(0) as u64;
        deck.entry = Some((transition.clone_for_incoming(), transition.incoming_shaper()));
        if let Ok(mut r) = current.rates.lock() {
            r.outgoing = Some(transition.outgoing_rate_fn());
        }
        let shaper = transition.outgoing_shaper();
        self.exit = Some((transition, shaper));
        self.next = Some(deck);
        true
    }

    /// States how long the current track is, when that was not known as
    /// it started. Call it before lining up the track after it. Does
    /// nothing once the next track is audible.
    pub fn set_current_total(&mut self, total_frames: u64) {
        if self.next.as_ref().is_some_and(|n| n.pos > 0) {
            return;
        }
        if let Some(c) = self.current.as_mut() {
            // Keep what a stretched way in added to or took off its length.
            let shift = c.total as i64 - c.base_total as i64;
            c.base_total = total_frames;
            c.total = (total_frames as i64).saturating_add(shift).max(0) as u64;
        }
    }

    /// Ends `deck` now, with a short fade.
    fn retire(&mut self, deck: Deck) {
        self.events.push(QueueEvent::Ended { id: deck.id });
        let total = ((CUT_FADE * self.rate as f64) as u32).max(1);
        self.dying = (!deck.done).then_some(Dying { deck, left: total, total });
    }

    fn detach_exit(&mut self) {
        self.exit = None;
        if let Some(c) = self.current.as_ref() {
            if let Ok(mut r) = c.rates.lock() {
                r.outgoing = None;
            }
        }
    }

    /// Pauses or resumes. Both tracks of a running transition stop and
    /// continue together, exactly where they were.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Jumps to the lined-up track now. If its transition has not started
    /// it plays from its beginning, unshaped; if it has, it carries on as
    /// planned and only the outgoing track is cut. Returns false when
    /// nothing is lined up.
    pub fn skip_to_next(&mut self) -> bool {
        let Some(mut next) = self.next.take() else { return false };
        if next.pos == 0 {
            next.drop_entry();
        }
        self.detach_exit();
        if let Some(old) = self.current.take() {
            self.retire(old);
        }
        self.install(next);
        true
    }

    /// Stops playback and empties the mixer.
    pub fn stop(&mut self) {
        self.detach_exit();
        if let Some(old) = self.current.take() {
            self.retire(old);
            self.end_next();
            self.events.push(QueueEvent::Idle);
        }
        self.next = None;
    }

    /// Drops the lined-up track, reporting it as ended if it had started.
    fn end_next(&mut self) {
        if let Some(next) = self.next.take() {
            if next.pos > 0 {
                self.events.push(QueueEvent::Ended { id: next.id });
            }
        }
    }

    /// Seeks in the track shown as playing. Returns false if its source
    /// cannot seek; nothing changes then.
    ///
    /// During a transition: once the incoming track is the one shown as
    /// playing, the seek applies to it and the outgoing track is cut. Before
    /// that point the seek applies to the outgoing track and the transition
    /// is called off; the incoming track is reported with
    /// [`QueueEvent::NextDropped`] so it can be lined up again.
    ///
    /// Seeking the current track to a point inside its planned overlap
    /// (while the next track has not started) starts the next track equally
    /// far in, so the transition sounds as it would have.
    pub fn seek_current(&mut self, frame: u64) -> bool {
        let next_audible = self.next.as_ref().is_some_and(|n| n.pos > 0);
        if next_audible && self.next.as_ref().is_some_and(|n| n.announced) {
            let Some(next) = self.next.as_mut() else { return false };
            if !next.src.seek(frame) {
                return false;
            }
            let Some(mut next) = self.next.take() else { return false };
            next.drop_entry();
            next.pos = frame;
            next.sought_to = frame;
            next.done = false;
            self.detach_exit();
            if let Some(old) = self.current.take() {
                self.retire(old);
            }
            self.install(next);
            return true;
        }
        let Some(current) = self.current.as_mut() else { return false };
        if !current.src.seek(frame) {
            return false;
        }
        current.drop_entry();
        current.pos = frame;
        current.sought_to = frame;
        current.done = false;
        if next_audible {
            if let Some(n) = self.next.take() {
                self.events.push(QueueEvent::NextDropped { id: n.id });
            }
            self.detach_exit();
        }
        true
    }

    /// Forgets the short fade-out of a track that was just replaced, for
    /// a caller that fades its output itself and drops what was buffered:
    /// there the old track would otherwise be heard coming back for a
    /// moment on top of the new one.
    pub fn drop_cut_tail(&mut self) {
        self.dying = None;
    }

    /// Drops the lined-up track unless it is already audible.
    pub fn clear_next(&mut self) -> bool {
        if self.next.as_ref().is_some_and(|n| n.pos > 0) {
            return false;
        }
        self.next = None;
        self.exit = None;
        if let Some(c) = self.current.as_ref() {
            if let Ok(mut r) = c.rates.lock() {
                r.outgoing = None;
            }
        }
        true
    }

    /// Jumps the current track ahead, for auditioning a transition. Does
    /// nothing once the next track is audible.
    pub fn skip_current_to(&mut self, frame: u64) {
        if self.next.as_ref().is_some_and(|n| n.pos > 0) {
            return;
        }
        if let Some(c) = self.current.as_mut() {
            if frame > c.pos {
                c.src.skip(frame - c.pos);
                c.pos = frame;
            }
        }
    }

    /// The frame of the current track at which the next one comes in.
    pub fn next_starts_at(&self) -> Option<u64> {
        self.exit.as_ref().map(|(t, _)| t.incoming_start_frame())
    }

    pub fn has_next(&self) -> bool {
        self.next.is_some()
    }

    pub fn is_idle(&self) -> bool {
        self.current.is_none() && self.dying.is_none()
    }

    pub fn current_position(&self) -> Option<(u64, u64)> {
        self.current.as_ref().map(|c| (c.id, c.pos))
    }

    /// The lined-up track and how far into it playback is; zero until its
    /// transition starts.
    pub fn next_position(&self) -> Option<(u64, u64)> {
        self.next.as_ref().map(|n| (n.id, n.pos))
    }

    /// The track to show as playing and how far into it playback is. During
    /// a transition this moves to the incoming track at the handover.
    pub fn shown_position(&self) -> Option<(u64, u64)> {
        match self.next.as_ref() {
            Some(next) if next.announced => Some((next.id, next.pos)),
            _ => self.current_position(),
        }
    }

    /// Whether a track being mixed has fewer than `frames` ready to read,
    /// so that rendering now would have to wait for it.
    pub fn starved(&self, frames: u64) -> bool {
        let short = |deck: &Deck| !deck.done && deck.src.buffered().is_some_and(|b| b < frames);
        // The next track counts once it is audible, or about to be.
        let next_soon = match (self.current.as_ref(), self.exit.as_ref()) {
            (Some(c), Some((tr, _))) => c.pos + frames >= tr.incoming_start_frame(),
            _ => false,
        };
        self.current.as_ref().is_some_and(short)
            || self.next.as_ref().is_some_and(|n| (n.pos > 0 || next_soon) && short(n))
    }

    /// Whether the output right now is tracks played as they are: nothing
    /// fading, shaped or stretched, now or within the next second or so.
    /// Tracks joined end to end without a fade count as plain.
    pub fn is_plain(&self, frames: u64) -> bool {
        let Some(current) = self.current.as_ref() else { return self.dying.is_none() };
        let bare = is_bare;
        let leaving = match self.exit.as_ref() {
            Some((tr, _)) if !bare(tr) => {
                current.pos + frames + tr.lead_frames() + u64::from(self.rate) >= tr.incoming_start_frame()
            }
            _ => false,
        };
        let arriving = current.entry.as_ref().is_some_and(|(tr, _)| !bare(tr));
        self.dying.is_none() && !leaving && !arriving
    }

    pub fn drain_events(&mut self) -> std::vec::Drain<'_, QueueEvent> {
        self.stamps.clear();
        self.events.drain(..)
    }

    /// Like [`drain_events`](Self::drain_events), with how many rendered
    /// frames ago each thing happened: a track that ends in the middle of
    /// a block ended that many frames before the end of what `render`
    /// wrote.
    pub fn drain_events_aged(&mut self) -> impl Iterator<Item = (QueueEvent, u64)> + '_ {
        let clock = self.clock;
        self.stamps.resize(self.events.len(), clock);
        self.events.drain(..).zip(self.stamps.drain(..)).map(move |(event, at)| (event, clock - at))
    }

    /// Makes `deck` the current track.
    fn install(&mut self, mut deck: Deck) {
        if deck.pos == 0 {
            self.events.push(QueueEvent::Started { id: deck.id });
        }
        if !deck.announced {
            deck.announced = true;
            self.events.push(QueueEvent::NowPlaying { id: deck.id });
        }
        self.current = Some(deck);
    }

    /// Frees what `render` has finished with. Call it from outside the
    /// audio path, for instance wherever events are handled. Nothing breaks
    /// if it is never called: once a few items have built up, `render` frees
    /// them itself.
    pub fn drop_retired(&mut self) {
        self.retired.clear();
    }

    fn retire_later(&mut self, item: Retired) {
        if self.retired.len() == self.retired.capacity() {
            self.retired.clear();
        }
        self.retired.push(item);
    }

    fn promote(&mut self) {
        if let Some(old) = self.current.take() {
            self.events.push(QueueEvent::Ended { id: old.id });
            self.retire_later(Retired::Deck(old));
        }
        if let Some(exit) = self.exit.take() {
            self.retire_later(Retired::Exit(exit));
        }
        match self.next.take() {
            Some(next) => self.install(next),
            None => self.events.push(QueueEvent::Idle),
        }
    }

    /// Fills `out` (interleaved stereo). Silence is written when idle.
    pub fn render(&mut self, out: &mut [f32]) {
        let frames = out.len() / CHANNELS;
        let fade = (PAUSE_FADE * self.rate as f64).max(1.0) as f32;
        // When pausing, only the frames of the fade-out are consumed.
        let live = if self.paused { ((self.pause_gain * fade).ceil() as usize).min(frames) } else { frames };
        out[live * CHANNELS..].fill(0.0);
        if live == 0 {
            return;
        }
        let out = &mut out[..live * CHANNELS];
        self.mix(out, false);
        self.clock += (frames - live) as u64;

        // Ramp into or out of pause.
        let target = if self.paused { 0.0 } else { 1.0 };
        if self.pause_gain != target {
            let step = 1.0 / fade;
            for frame in out.chunks_exact_mut(CHANNELS) {
                self.pause_gain = if self.paused {
                    (self.pause_gain - step).max(0.0)
                } else {
                    (self.pause_gain + step).min(1.0)
                };
                for v in frame {
                    *v *= self.pause_gain;
                }
            }
        }
    }

    /// Like [`render`](Self::render), but stops where the lined-up track
    /// becomes the current one, so that the track after it can be lined up
    /// before another frame is rendered: its transition may be due at
    /// once. Returns the frames rendered; call again for the rest.
    pub fn render_part(&mut self, out: &mut [f32]) -> usize {
        if self.paused || self.pause_gain != 1.0 {
            self.render(out);
            return out.len() / CHANNELS;
        }
        self.mix(out, true)
    }

    fn mix(&mut self, out: &mut [f32], stop_at_promotion: bool) -> usize {
        let mut frames = out.len() / CHANNELS;
        out.fill(0.0);
        let mut done = 0usize;
        // What happened between renders happened at this point.
        let base = self.clock;
        self.stamps.resize(self.events.len(), base);
        while done < frames {
            let Some(current) = self.current.as_mut() else { break };
            let seg = &mut out[done * CHANNELS..frames * CHANNELS];
            let want = seg.len() / CHANNELS;
            let block_start = current.pos;
            let sought_to = current.sought_to;

            let exit_time = self.exit.as_ref().map(|(t, _)| t.outgoing_time(block_start));
            let got = current.read(seg);
            if let (Some((_, shaper)), Some(t)) = (self.exit.as_mut(), exit_time) {
                shaper.process(t, &mut seg[..got * CHANNELS]);
            }
            let current_done = current.done;

            // Mix in the next track from the frame its plan says it starts.
            let mut next_reach = 0usize;
            if let (Some(next), Some((tr, _))) = (self.next.as_mut(), self.exit.as_ref()) {
                // A join end to end waits for the track to really end: its
                // stated length may be off, and starting on a stated frame
                // would then play the two on top of each other.
                let start = if is_bare(tr) { u64::MAX } else { tr.incoming_start_frame() };
                let span = if current_done { got } else { want };
                let offset = if next.pos > 0 {
                    0
                } else {
                    (start.saturating_sub(block_start) as usize).min(span)
                };
                if offset < span && !next.done {
                    let n = (span - offset) * CHANNELS;
                    if self.scratch.len() < n {
                        self.scratch.resize(n, 0.0);
                    }
                    if next.pos == 0 {
                        self.events.push(QueueEvent::Started { id: next.id });
                        if sought_to > start && block_start > start {
                            let late = block_start - start;
                            next.src.skip(late);
                            next.pos = late;
                        }
                    }
                    let got_next = next.read(&mut self.scratch[..n]);
                    for (d, s) in seg[offset * CHANNELS..].iter_mut().zip(&self.scratch[..got_next * CHANNELS]) {
                        *d += *s;
                    }
                    next_reach = offset + got_next;
                    if !next.announced && next.pos >= tr.handover_frames() {
                        next.announced = true;
                        self.events.push(QueueEvent::NowPlaying { id: next.id });
                    }
                    self.stamps.resize(self.events.len(), base + (done + offset) as u64);
                }
            }

            if current_done {
                done += got.max(next_reach.min(got));
                self.promote();
                self.stamps.resize(self.events.len(), base + done as u64);
                if got == 0 && next_reach == 0 && self.current.is_none() {
                    break;
                }
                if stop_at_promotion && self.current.is_some() && self.next.is_none() && done < frames {
                    frames = done;
                    break;
                }
            } else {
                done += want;
            }
        }

        // A track that was cut short fades out underneath.
        if let Some(d) = self.dying.as_mut() {
            let n = (d.left as usize).min(frames);
            if self.scratch.len() < n * CHANNELS {
                self.scratch.resize(n * CHANNELS, 0.0);
            }
            let got = d.deck.read(&mut self.scratch[..n * CHANNELS]);
            for (i, (o, s)) in
                out[..frames * CHANNELS].chunks_exact_mut(CHANNELS).zip(self.scratch[..got * CHANNELS].chunks_exact(CHANNELS)).enumerate()
            {
                let g = (d.left - i as u32) as f32 / d.total as f32;
                for (o, s) in o.iter_mut().zip(s) {
                    *o += s * g;
                }
            }
            d.left -= got as u32;
            if d.left == 0 || got < n {
                if let Some(d) = self.dying.take() {
                    self.retire_later(Retired::Deck(d.deck));
                }
            }
        }
        self.clock = base + frames as u64;
        frames
    }
}

impl PlannedTransition {
    /// A copy kept by the incoming deck for timing its shaper.
    fn clone_for_incoming(&self) -> PlannedTransition {
        PlannedTransition::new(self.plan().clone(), self.rate_hz(), self.incoming_start_frame() + self.lead_frames())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sweeter::Fade;

    struct Const(f32, u64);
    impl PcmSource for Const {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = ((out.len() / CHANNELS) as u64).min(self.1) as usize;
            out[..n * CHANNELS].fill(self.0);
            self.1 -= n as u64;
            n
        }
    }

    fn run(m: &mut QueueMixer, block: usize) -> (Vec<f32>, Vec<QueueEvent>) {
        let mut all = Vec::new();
        let mut events = Vec::new();
        let mut buf = vec![0.0; block * CHANNELS];
        for _ in 0..10_000 {
            m.render(&mut buf);
            all.extend(buf.iter().step_by(CHANNELS));
            events.extend(m.drain_events());
            if m.is_idle() {
                break;
            }
        }
        (all, events)
    }

    /// A seekable source whose value says which track it is.
    struct Tape {
        value: f32,
        len: u64,
        pos: u64,
    }
    impl Tape {
        fn new(value: f32, len: u64) -> Box<Self> {
            Box::new(Self { value, len, pos: 0 })
        }
    }
    impl PcmSource for Tape {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = ((out.len() / CHANNELS) as u64).min(self.len - self.pos) as usize;
            out[..n * CHANNELS].fill(self.value);
            self.pos += n as u64;
            n
        }
        fn seek(&mut self, frame: u64) -> bool {
            self.pos = frame.min(self.len);
            true
        }
        fn skip(&mut self, frames: u64) {
            self.pos = (self.pos + frames).min(self.len);
        }
    }

    fn pull(m: &mut QueueMixer, frames: usize) -> Vec<f32> {
        let mut buf = vec![0.0; frames * CHANNELS];
        m.render(&mut buf);
        buf.iter().step_by(CHANNELS).copied().collect()
    }

    #[test]
    fn pause_freezes_and_resumes_in_place() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.5, 10_000), 10_000);
        pull(&mut m, 500);
        m.set_paused(true);
        let fade = pull(&mut m, 100);
        assert_eq!(*fade.last().unwrap(), 0.0);
        assert!(fade[0] > 0.0 && fade[0] < 0.5);
        let at = m.current_position().unwrap().1;
        assert!(pull(&mut m, 300).iter().all(|v| *v == 0.0));
        assert_eq!(m.current_position().unwrap().1, at, "nothing is consumed while paused");
        m.set_paused(false);
        let back = pull(&mut m, 100);
        assert!(back[0] < 0.5);
        assert_eq!(*back.last().unwrap(), 0.5);
    }

    #[test]
    fn pause_during_a_transition_holds_both_tracks() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 3000), 3000);
        m.set_next(2, Tape::new(0.5, 3000), 3000, Plan { overlap: 2.0, ..Default::default() });
        pull(&mut m, 1500);
        m.set_paused(true);
        pull(&mut m, 2000);
        m.set_paused(false);
        pull(&mut m, 100);
        // Still inside the overlap: both sound.
        assert_eq!(pull(&mut m, 10)[5], 0.75);
    }

    #[test]
    fn skip_before_the_transition_starts_the_next_track_clean() {
        let mut plan = Plan { overlap: 2.0, ..Default::default() };
        plan.in_fade = Fade { start: 0.0, length: 2.0, floor: 0.0, style: 0 };
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 9000), 9000);
        m.set_next(2, Tape::new(0.5, 3000), 3000, plan);
        pull(&mut m, 1000);
        assert!(m.skip_to_next());
        let out = pull(&mut m, 200);
        // The old track fades away within 50 ms; the new one is at full
        // level from its first frame, without the planned fade-in.
        assert!(out[0] > 0.5 && out[0] <= 0.75);
        assert_eq!(out[60], 0.5);
        let events: Vec<_> = m.drain_events().collect();
        assert!(events.contains(&QueueEvent::Ended { id: 1 }));
        assert!(events.contains(&QueueEvent::NowPlaying { id: 2 }));
        assert_eq!(m.current_position().unwrap().0, 2);
        assert!(!m.skip_to_next());
    }

    #[test]
    fn skip_during_the_transition_cuts_only_the_outgoing_track() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 3000), 3000);
        m.set_next(2, Tape::new(0.5, 3000), 3000, Plan { overlap: 2.0, ..Default::default() });
        pull(&mut m, 1500);
        assert!(m.skip_to_next());
        let out = pull(&mut m, 200);
        assert_eq!(out[100], 0.5);
        // Track 2 carried on from where it was (500 frames in).
        assert_eq!(m.current_position().unwrap(), (2, 700));
    }

    #[test]
    fn seek_into_the_overlap_keeps_the_transition_aligned() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        m.set_next(2, Tape::new(0.5, 5000), 5000, Plan { overlap: 2.0, ..Default::default() });
        pull(&mut m, 100);
        // The overlap runs from 3000 to 5000; land 500 frames into it.
        assert!(m.seek_current(3500));
        let out = pull(&mut m, 2000);
        assert_eq!(out[0], 0.75);
        assert_eq!(out[1499], 0.75);
        assert_eq!(out[1500], 0.5);
        // Track 2 is as far along as if nothing had been skipped.
        assert_eq!(m.current_position().unwrap(), (2, 2500));
    }

    #[test]
    fn a_track_lined_up_after_a_seek_into_the_overlap_is_aligned_too() {
        let plan = || Plan { overlap: 2.0, ..Default::default() };
        // Planned again before the next block, as when an analysis comes in.
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        m.set_next(2, Tape::new(0.5, 5000), 5000, plan());
        pull(&mut m, 100);
        assert!(m.seek_current(3500));
        assert!(m.clear_next());
        assert!(m.set_next(2, Tape::new(0.5, 5000), 5000, plan()));
        assert_eq!(pull(&mut m, 2000)[0], 0.75);
        assert_eq!(m.current_position().unwrap(), (2, 2500));

        // Within an overlap that is sounding, to another place in it.
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        let mut late = plan();
        late.in_fade = Fade { start: 1.5, length: 0.4, floor: 0.0, style: 0 };
        m.set_next(2, Tape::new(0.5, 5000), 5000, late.clone());
        pull(&mut m, 3200);
        assert!(m.seek_current(4000));
        assert!(!m.has_next());
        assert!(m.set_next(2, Tape::new(0.5, 5000), 5000, late));
        pull(&mut m, 1500);
        assert_eq!(m.current_position().unwrap(), (2, 2500));

        // One that is only late, with no seek, begins at its beginning.
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        pull(&mut m, 3500);
        m.set_next(2, Tape::new(0.5, 5000), 5000, plan());
        pull(&mut m, 1600);
        assert_eq!(m.current_position().unwrap(), (2, 1600));
    }

    #[test]
    fn seek_back_during_the_overlap_calls_the_transition_off() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        // Hand-over late in the overlap, so track 1 is still "playing".
        let mut plan = Plan { overlap: 2.0, ..Default::default() };
        plan.in_fade = Fade { start: 1.5, length: 0.4, floor: 0.0, style: 0 };
        m.set_next(2, Tape::new(0.5, 5000), 5000, plan);
        pull(&mut m, 3200);
        m.drain_events().for_each(drop);
        assert!(m.seek_current(1000));
        let events: Vec<_> = m.drain_events().collect();
        assert_eq!(events, vec![QueueEvent::NextDropped { id: 2 }]);
        assert!(!m.has_next());
        assert_eq!(pull(&mut m, 10)[5], 0.25);
        // The same track can be lined up again.
        assert!(m.set_next(2, Tape::new(0.5, 5000), 5000, Plan { overlap: 2.0, ..Default::default() }));
    }

    #[test]
    fn seek_after_the_handover_applies_to_the_incoming_track() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.25, 5000), 5000);
        m.set_next(2, Tape::new(0.5, 5000), 5000, Plan { overlap: 2.0, ..Default::default() });
        pull(&mut m, 4000);
        let events: Vec<_> = m.drain_events().collect();
        assert!(events.contains(&QueueEvent::NowPlaying { id: 2 }), "{events:?}");
        assert!(m.seek_current(4000));
        let out = pull(&mut m, 200);
        assert_eq!(out[100], 0.5);
        assert_eq!(m.current_position().unwrap(), (2, 4200));
        assert!(m.drain_events().any(|e| e == QueueEvent::Ended { id: 1 }));
    }

    #[test]
    fn seek_fails_cleanly_on_a_source_that_cannot_seek() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Box::new(Const(0.25, 5000)), 5000);
        pull(&mut m, 100);
        assert!(!m.seek_current(2000));
        assert_eq!(m.current_position().unwrap(), (1, 200 - 100));
    }

    #[test]
    fn stop_fades_out_and_goes_idle() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Tape::new(0.5, 5000), 5000);
        m.set_next(2, Tape::new(0.5, 5000), 5000, Plan::default());
        pull(&mut m, 100);
        m.stop();
        assert!(!m.is_idle(), "the fade-out is still to be played");
        let out = pull(&mut m, 100);
        assert!(out[0] > 0.0 && out[60] == 0.0);
        assert!(m.is_idle());
        let events: Vec<_> = m.drain_events().collect();
        assert!(events.contains(&QueueEvent::Idle));
    }

    #[test]
    fn gapless_join_is_sample_accurate() {
        for block in [64, 100, 1000] {
            let mut m = QueueMixer::new(1000);
            m.play_now(1, Box::new(Const(0.25, 1500)), 1500);
            assert!(m.set_next(2, Box::new(Const(0.5, 700)), 700, Plan::default()));
            let (out, events) = run(&mut m, block);
            assert_eq!(out[1499], 0.25, "block {block}");
            assert_eq!(out[1500], 0.5, "block {block}");
            assert_eq!(out[2199], 0.5);
            assert_eq!(out[2200], 0.0);
            assert_eq!(events.last(), Some(&QueueEvent::Idle));
            assert!(events.contains(&QueueEvent::NowPlaying { id: 2 }));
        }
    }

    #[test]
    fn overlap_sums_and_three_tracks_chain() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Box::new(Const(0.25, 5000)), 5000);
        m.set_next(2, Box::new(Const(0.5, 4000)), 4000, Plan { overlap: 2.0, ..Default::default() });
        let mut out = Vec::new();
        let mut buf = vec![0.0; 128 * CHANNELS];
        let mut queued_third = false;
        for _ in 0..200 {
            m.render(&mut buf);
            out.extend(buf.iter().step_by(CHANNELS).copied());
            let events: Vec<_> = m.drain_events().collect();
            if events.contains(&QueueEvent::Ended { id: 1 }) && !queued_third {
                queued_third = true;
                assert!(m.set_next(3, Box::new(Const(1.0, 2000)), 2000, Plan { overlap: 1.0, ..Default::default() }));
            }
            if m.is_idle() {
                break;
            }
        }
        assert_eq!(out[2999], 0.25);
        assert_eq!(out[3000], 0.75);
        assert_eq!(out[4999], 0.75);
        assert_eq!(out[5000], 0.5);
        // Track 2 runs from 3000 to 7000; track 3 comes in a second early.
        assert_eq!(out[5999], 0.5);
        assert_eq!(out[6000], 1.5);
        assert_eq!(out[7000], 1.0);
        assert_eq!(out[7999], 1.0);
        assert_eq!(out[8000], 0.0);
    }

    #[test]
    fn fades_shape_both_sides() {
        let mut plan = Plan { overlap: 4.0, ..Default::default() };
        plan.out_fade = Fade { start: 1.0, length: 2.0, floor: 0.0, style: 0 };
        plan.in_fade = Fade { start: 1.0, length: 2.0, floor: 0.0, style: 0 };
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Box::new(Const(1.0, 8000)), 8000);
        m.set_next(2, Box::new(Const(1.0, 8000)), 8000, plan);
        let (out, _) = run(&mut m, 100);
        // Before the fades only the outgoing track sounds; in the middle the
        // two are at equal power; afterwards only the incoming one.
        assert!((out[4500] - 1.0).abs() < 0.02);
        assert!((out[6000] - 2.0 * (0.5f32).sqrt()).abs() < 0.03);
        assert!((out[7500] - 1.0).abs() < 0.02);
        assert!((out[9000] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn next_cannot_change_once_audible() {
        let mut m = QueueMixer::new(1000);
        m.play_now(1, Box::new(Const(0.25, 3000)), 3000);
        m.set_next(2, Box::new(Const(0.5, 3000)), 3000, Plan { overlap: 2.0, ..Default::default() });
        let mut buf = vec![0.0; 1500 * CHANNELS];
        m.render(&mut buf);
        assert!(!m.clear_next());
        assert!(!m.set_next(3, Box::new(Const(0.5, 10)), 10, Plan::default()));
    }
}
