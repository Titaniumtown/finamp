//! Renders a planned transition: per-side shaping (fades, filter sweeps,
//! band swaps), tempo stretching, and the arithmetic that places the two
//! tracks against each other.
//!
//! Signal order per track: source, then the time stretcher (only while the
//! plan changes that track's tempo), then the [`Shaper`], then the mix.

mod shaper;
mod simd;
mod stretch;

#[cfg(test)]
mod tests;

pub use shaper::Shaper;
pub use simd::instruction_set as stretcher_instruction_set;
pub use stretch::TimeStretcher;

use crate::source::PcmSource;
use crate::sweeter::types::{Plan, Side};
use crate::CHANNELS;

/// How often, in output frames, a bypassed [`StretchedSource`] asks its rate
/// function whether stretching should start.
const RATE_CHECK_FRAMES: u64 = 256;
/// Source frames fed to the stretcher at a time. The stretcher's output
/// does not depend on this; small feeds spread its work evenly over the
/// blocks instead of doing sixteen frames' worth in one of them.
const FEED_FRAMES: usize = 512;
/// The outgoing track's stretcher is switched in this long before its tempo
/// ramp starts.
const RAMP_LEAD_SECS: f64 = 1.0;
/// Rate that stands in for 1 while the outgoing stretcher has to stay
/// switched in (at exactly 1 it would lock into passthrough for good).
const HELD_RATE: f64 = 0.999999;

/// Output time (seconds) to tempo ratio.
pub type RateFn = Box<dyn FnMut(f64) -> f64 + Send>;

/// A source whose tempo follows a rate function.
///
/// The rate function is given output time in seconds, counted from the
/// first frame this wrapper delivers (skipped frames included), and returns
/// the tempo ratio (above 1 is faster).
///
/// While the rate is exactly 1.0 and no stretched audio is pending, reads
/// go straight to the wrapped source and are bit-exact. The rate is checked
/// every 256 output frames, one check ahead; when it is about to leave 1.0
/// the exact frame is searched for and the stretcher is switched in from
/// that frame on. Once the rate has stayed at exactly 1.0
/// long enough for the stretcher to settle (about half a second) and its
/// buffered audio has been played, reads go straight through again.
pub struct StretchedSource {
    inner: Box<dyn PcmSource>,
    rate_at: RateFn,
    sr: f64,
    /// There only while it is switched in: it holds several megabytes,
    /// and most tracks are never stretched.
    stretcher: Option<TimeStretcher>,
    rate: u32,
    engaged: bool,
    /// Output frame at which the stretcher was switched in.
    engaged_at: u64,
    /// A rate check has already found that stretching starts at this frame.
    engage_next_at: Option<u64>,
    out_frames: u64,
    feed: Vec<f32>,
    inner_ended: bool,
    /// Sum of the shifts left behind by stretches that have settled.
    shift_total: i64,
}

impl StretchedSource {
    pub fn new(inner: Box<dyn PcmSource>, rate: u32, rate_at: RateFn) -> Self {
        Self {
            inner,
            rate_at,
            sr: rate.max(1) as f64,
            stretcher: None,
            rate,
            engaged: false,
            engaged_at: 0,
            engage_next_at: None,
            out_frames: 0,
            feed: vec![0.0; FEED_FRAMES * CHANNELS],
            inner_ended: false,
            shift_total: 0,
        }
    }

    /// True while reads go straight to the wrapped source.
    pub fn is_bypassed(&self) -> bool {
        !self.engaged
    }

    /// Frames delivered (or skipped) so far.
    pub fn position(&self) -> u64 {
        self.out_frames
    }

    /// How many more frames this source has delivered than it has taken
    /// from the wrapped one, in seconds, as of the last time the stretcher
    /// settled. Zero if it never stretched.
    pub fn shift_seconds(&self) -> f64 {
        self.shift_total as f64 / self.sr
    }
}

impl PcmSource for StretchedSource {
    fn buffered(&self) -> Option<u64> {
        self.inner.buffered()
    }

    fn lacks(&self, frames: u64) -> bool {
        self.inner.lacks(frames)
    }

    fn trouble(&self) -> crate::error::Trouble {
        self.inner.trouble()
    }

    fn read(&mut self, out: &mut [f32]) -> usize {
        let total = out.len() / CHANNELS;
        let mut done = 0usize;
        while done < total {
            if !self.engaged {
                if self.inner_ended {
                    break;
                }
                if self.engage_next_at == Some(self.out_frames) {
                    self.engage_next_at = None;
                    self.stretcher = Some(TimeStretcher::new(self.rate));
                    self.engaged = true;
                    self.engaged_at = self.out_frames;
                    continue;
                }
                // Find how far the rate stays at 1, then read that in one go.
                let room = total - done;
                let mut span = 0usize;
                let mut pos = self.out_frames;
                while span < room {
                    if let Some(at) = self.engage_next_at {
                        // Already known where stretching starts.
                        if pos >= at {
                            break;
                        }
                        let step = (room - span).min((at - pos) as usize);
                        span += step;
                        pos += step as u64;
                        continue;
                    }
                    if pos % RATE_CHECK_FRAMES == 0 {
                        let sr = self.sr;
                        let mut stretching = |frame: u64| (self.rate_at)(frame as f64 / sr) != 1.0;
                        if stretching(pos) {
                            self.engage_next_at = Some(pos);
                            break;
                        }
                        // Look one check ahead and, if the rate changes before
                        // it, find the exact frame, so that the stretcher
                        // starts on that frame and not on the next check.
                        let next = pos + RATE_CHECK_FRAMES;
                        if stretching(next) {
                            let (mut lo, mut hi) = (pos, next);
                            while hi - lo > 1 {
                                let mid = lo + (hi - lo) / 2;
                                if stretching(mid) {
                                    hi = mid;
                                } else {
                                    lo = mid;
                                }
                            }
                            self.engage_next_at = Some(hi);
                            continue;
                        }
                    }
                    let step = (room - span).min((RATE_CHECK_FRAMES - pos % RATE_CHECK_FRAMES) as usize);
                    span += step;
                    pos += step as u64;
                }
                if span == 0 {
                    continue;
                }
                let got = self.inner.read(&mut out[done * CHANNELS..(done + span) * CHANNELS]).min(span);
                done += got;
                self.out_frames += got as u64;
                if got < span {
                    self.inner_ended = true;
                    self.engage_next_at = None;
                }
                continue;
            }

            let Some(stretcher) = self.stretcher.as_mut() else {
                self.engaged = false;
                continue;
            };
            let got = stretcher.pull(&mut out[done * CHANNELS..total * CHANNELS]);
            done += got;
            self.out_frames += got as u64;
            if done == total {
                break;
            }
            if stretcher.is_passthrough() && stretcher.available() == 0 {
                // Everything the stretcher held has been played; from here
                // the wrapped source continues seamlessly.
                self.shift_total += stretcher.shift_frames();
                self.engaged = false;
                self.stretcher = None;
                continue;
            }
            if self.inner_ended {
                if stretcher.available() == 0 {
                    break;
                }
                continue;
            }
            let fed = self.inner.read(&mut self.feed).min(FEED_FRAMES);
            let base = self.engaged_at as f64 / self.sr;
            let rate_at = &mut self.rate_at;
            let mut rate = |t: f64| rate_at(base + t);
            if fed > 0 {
                stretcher.push_with(&self.feed[..fed * CHANNELS], &mut rate);
            }
            if fed < FEED_FRAMES {
                self.inner_ended = true;
                stretcher.finish_with(&mut rate);
            }
        }
        done
    }

    fn seek(&mut self, frame: u64) -> bool {
        // Positions here count delivered frames, which differ from the
        // wrapped source's by whatever stretching has shifted so far.
        let shift = self.shift_total + self.stretcher.as_ref().map_or(0, |s| s.shift_frames());
        if !self.inner.seek((frame as i64 - shift).max(0) as u64) {
            return false;
        }
        if self.engaged {
            self.shift_total = shift;
        }
        self.stretcher = None;
        self.engaged = false;
        self.engage_next_at = None;
        self.inner_ended = false;
        self.out_frames = frame;
        true
    }

    fn skip(&mut self, frames: u64) {
        if !self.engaged && self.engage_next_at.is_none() {
            // Bypassed: skip in the wrapped source. Rate checks inside the
            // skipped span are not made.
            self.inner.skip(frames);
            self.out_frames += frames;
            return;
        }
        let mut left = frames;
        let mut buf = [0.0f32; 1024];
        while left > 0 {
            let want = (left as usize).min(buf.len() / CHANNELS);
            let got = self.read(&mut buf[..want * CHANNELS]);
            if got == 0 {
                break;
            }
            left -= got as u64;
        }
    }
}

/// Places the two tracks of a planned transition against each other.
///
/// # Time bases
///
/// * **Plan time** is seconds from the moment the incoming track's first
///   frame is heard. The plan's fades, swaps and rates are all in plan time.
/// * **Outgoing frames** are frames the outgoing track has *delivered to
///   the mix* since its own start, after any stretching. Up to the start of
///   the overlap this equals its source position, unless the track was
///   itself stretched when it came in; in that case pass a total that
///   includes that shift (see [`incoming_shift_seconds`]).
/// * **Incoming frames** are frames the incoming track has delivered since
///   it started, so incoming frame `n` is at plan time `n / rate`.
///
/// The incoming track starts when the outgoing one reaches
/// [`incoming_start_frame`]. Without a tempo ramp that is `overlap` seconds
/// before the outgoing track's end. With one, the outgoing track uses up
/// more or less of its own audio during the overlap, and the start moves so
/// that it still ends `overlap` seconds after the incoming one starts.
///
/// [`incoming_shift_seconds`]: PlannedTransition::incoming_shift_seconds
/// [`incoming_start_frame`]: PlannedTransition::incoming_start_frame
pub struct PlannedTransition {
    plan: Plan,
    rate: u32,
    start_frame: u64,
}

impl PlannedTransition {
    /// `outgoing_total_frames` is the length of the outgoing track as it
    /// would be delivered without this transition.
    pub fn new(plan: Plan, rate: u32, outgoing_total_frames: u64) -> Self {
        let rate = rate.max(1);
        let lead = (Self::outgoing_seconds_of(&plan) * rate as f64).round().max(0.0) as u64;
        Self { start_frame: outgoing_total_frames.saturating_sub(lead), plan, rate }
    }

    fn ramps(plan: &Plan) -> bool {
        plan.ramps && plan.out_end_rate != 1.0
    }

    fn outgoing_seconds_of(plan: &Plan) -> f64 {
        if Self::ramps(plan) {
            plan.outgoing_played_seconds() as f64
        } else {
            plan.overlap as f64
        }
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// The sample rate frame counts refer to.
    pub fn rate_hz(&self) -> u32 {
        self.rate
    }

    /// Frames of the outgoing track left when the incoming one starts.
    pub fn lead_frames(&self) -> u64 {
        (self.outgoing_seconds() * self.rate as f64).round().max(0.0) as u64
    }

    /// Whether the outgoing track's tempo changes during the overlap.
    pub fn outgoing_is_stretched(&self) -> bool {
        Self::ramps(&self.plan)
    }

    /// Whether the incoming track starts at another tempo than its own.
    pub fn incoming_is_stretched(&self) -> bool {
        self.plan.rate != 1.0
    }

    /// Seconds of the outgoing track's own audio left when the incoming
    /// track starts.
    pub fn outgoing_seconds(&self) -> f64 {
        Self::outgoing_seconds_of(&self.plan)
    }

    /// The outgoing frame at which the incoming track's first frame is
    /// mixed in (plan time 0).
    pub fn incoming_start_frame(&self) -> u64 {
        self.start_frame
    }

    /// Frames from the incoming track's start to the outgoing track's end.
    pub fn overlap_frames(&self) -> u64 {
        (self.plan.overlap as f64 * self.rate as f64).round().max(0.0) as u64
    }

    /// Frames from the incoming track's start to the moment "now playing"
    /// should switch to it.
    pub fn handover_frames(&self) -> u64 {
        let h = self.plan.handover_seconds();
        (h.max(0.0) as f64 * self.rate as f64).round() as u64
    }

    /// Plan time of an outgoing frame.
    pub fn outgoing_time(&self, outgoing_frame: u64) -> f64 {
        (outgoing_frame as f64 - self.start_frame as f64) / self.rate as f64
    }

    /// Plan time of an incoming frame.
    pub fn incoming_time(&self, incoming_frame: u64) -> f64 {
        incoming_frame as f64 / self.rate as f64
    }

    /// Shaper for the outgoing track; give it [`outgoing_time`] of each
    /// block's first frame.
    ///
    /// [`outgoing_time`]: PlannedTransition::outgoing_time
    pub fn outgoing_shaper(&self) -> Shaper {
        Shaper::new(self.rate, Side::Outgoing, self.plan.clone())
    }

    /// Shaper for the incoming track; give it [`incoming_time`] of each
    /// block's first frame.
    ///
    /// [`incoming_time`]: PlannedTransition::incoming_time
    pub fn incoming_shaper(&self) -> Shaper {
        Shaper::new(self.rate, Side::Incoming, self.plan.clone())
    }

    /// Rate function for a [`StretchedSource`] around the outgoing track.
    /// Its time argument is seconds of outgoing frames, i.e. the wrapper
    /// must have been delivering the track since its frame 0.
    ///
    /// Without a tempo ramp it is 1.0 throughout. With one it is 1.0 until
    /// a second before the overlap, then follows the plan, with a value a
    /// hair under 1 wherever the plan says exactly 1 so that the stretcher
    /// stays switched in until the track ends.
    pub fn outgoing_rate_fn(&self) -> RateFn {
        if !self.outgoing_is_stretched() {
            return Box::new(|_| 1.0);
        }
        let plan = self.plan.clone();
        let rate = self.rate as f64;
        let start = self.start_frame as f64 / rate;
        // Plexamp switches the stretcher in exactly this many frames before
        // the overlap, so the comparison is made in whole frames.
        let lead_frames = (RAMP_LEAD_SECS * rate).round() as i64;
        let first = self.start_frame as i64 - lead_frames;
        Box::new(move |secs| {
            let t = secs - start;
            if ((secs * rate).round() as i64) < first {
                return 1.0;
            }
            let r = plan.outgoing_rate_at(t as f32) as f64;
            if r == 1.0 {
                HELD_RATE
            } else {
                r
            }
        })
    }

    /// Rate function for a [`StretchedSource`] around the incoming track.
    /// Its time argument is plan time (seconds since the track started).
    pub fn incoming_rate_fn(&self) -> RateFn {
        let plan = self.plan.clone();
        Box::new(move |secs| plan.incoming_rate_at(secs as f32) as f64)
    }

    /// Expected lasting difference, in seconds, between what the incoming
    /// track has delivered and what it has used of its own audio once its
    /// tempo has settled. Add it (times the sample rate) to that track's
    /// length when it becomes the outgoing track of the next transition.
    pub fn incoming_shift_seconds(&self) -> f64 {
        if self.incoming_is_stretched() {
            (self.plan.overlap - self.plan.settled_overlap_seconds()) as f64
        } else {
            0.0
        }
    }
}
