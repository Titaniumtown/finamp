//! Compact storage for a track's analysis, so each track is analysed once.
//! Entries live in the `analysis` namespace of the engine's [`Store`].
//!
//! The curves are stored with the same precision the reference player uses
//! for its own stored analysis: levels in steps of 0.02 dB (16 bits), the
//! struck and kick curves in 256 steps over 0..2, times in milliseconds.
//! A track comes to roughly 50 KB.
//!
//! [`analyze_cached`] always hands back the stored form, also right after a
//! fresh analysis, so a transition never depends on whether the cache was
//! warm.

use std::path::Path;

use crate::analysis::{Ramp, RampPoint, TrackProfile};
use crate::decode::{analyze_full, DecodeError};
use crate::store::{Namespace, Store};
use crate::sweeter::{EdgeProfile, TrackEdges};

const MAGIC: &[u8; 3] = b"RAA";
/// Bump when the analysis or this layout changes; older entries are then
/// re-analysed.
pub const FORMAT_VERSION: u8 = 2;

/// Everything kept about one track.
#[derive(Clone, Debug)]
pub struct TrackAnalysis {
    pub profile: TrackProfile,
    pub edges: TrackEdges,
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    /// Steps of 0.02 in a signed 16-bit value.
    fn fine(&mut self, v: &[f32]) {
        self.u32(v.len() as u32);
        for x in v {
            let y = (x * 50.0).clamp(-32768.0, 32767.0);
            let q = if y.is_nan() { 0 } else { y.round() as i16 };
            self.0.extend_from_slice(&q.to_le_bytes());
        }
    }
    /// 0..2 in an unsigned byte.
    fn coarse(&mut self, v: &[f32]) {
        self.u32(v.len() as u32);
        for x in v {
            let y = (x * 127.5).clamp(0.0, 255.0);
            self.u8(if y.is_nan() { 0 } else { y.round() as u8 });
        }
    }
    fn millis(&mut self, v: &[f32]) {
        self.u32(v.len() as u32);
        for x in v {
            self.u32(if *x > 0.0 { (x * 1000.0).round() as u32 } else { 0 });
        }
    }
    fn ramp(&mut self, r: &Ramp) {
        self.u32(r.len() as u32);
        for p in r {
            self.f32(p.db);
            self.f32(p.t);
        }
    }
    fn profile(&mut self, p: &EdgeProfile) {
        self.fine(&p.level);
        self.fine(&p.bass_level);
        self.fine(&p.fast_level);
        self.fine(&p.onset);
        self.coarse(&p.struck);
        self.fine(&p.vocal);
        self.f32(p.beat_period);
        self.f32(p.beat_phase);
        self.f32(p.beat_confidence);
        self.millis(&p.beats);
        self.u8(if p.key < 0 { 0xff } else { p.key as u8 + if p.key_minor { 12 } else { 0 } });
        self.f32(p.key_confidence);
        self.coarse(&p.kick);
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.data.get(self.at..end)?;
        self.at = end;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        let v = f32::from_le_bytes(self.take(4)?.try_into().ok()?);
        v.is_finite().then_some(v)
    }
    /// A count that the remaining bytes can actually hold.
    fn count(&mut self, item: usize) -> Option<usize> {
        let n = self.u32()? as usize;
        (n.checked_mul(item)? <= self.data.len() - self.at).then_some(n)
    }
    fn fine(&mut self) -> Option<Vec<f32>> {
        let n = self.count(2)?;
        Some(self.take(n * 2)?.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 50.0).collect())
    }
    fn coarse(&mut self) -> Option<Vec<f32>> {
        let n = self.count(1)?;
        Some(self.take(n)?.iter().map(|b| *b as f32 / 127.5).collect())
    }
    fn millis(&mut self) -> Option<Vec<f32>> {
        let n = self.count(4)?;
        Some(
            self.take(n * 4)?
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 1000.0)
                .collect(),
        )
    }
    fn ramp(&mut self) -> Option<Ramp> {
        let n = self.count(8)?;
        (0..n).map(|_| Some(RampPoint { db: self.f32()?, t: self.f32()? })).collect()
    }
    fn profile(&mut self) -> Option<EdgeProfile> {
        let mut p = EdgeProfile { level: self.fine()?, ..Default::default() };
        p.bass_level = self.fine()?;
        p.fast_level = self.fine()?;
        p.onset = self.fine()?;
        p.struck = self.coarse()?;
        p.vocal = self.fine()?;
        p.beat_period = self.f32()?;
        p.beat_phase = self.f32()?;
        p.beat_confidence = self.f32()?;
        p.beats = self.millis()?;
        let key = self.u8()?;
        if key <= 23 {
            p.key = (key % 12) as i32;
            p.key_minor = key > 11;
        }
        p.key_confidence = self.f32()?;
        p.kick = self.coarse()?;
        Some(p)
    }
}

/// Packs an analysis. `vocal_id` names the vocal detector that produced it,
/// so entries made with another detector are not reused.
pub fn encode(a: &TrackAnalysis, vocal_id: u8) -> Vec<u8> {
    let mut w = Writer(Vec::with_capacity(60_000));
    w.0.extend_from_slice(MAGIC);
    w.u8(FORMAT_VERSION);
    w.u8(vocal_id);
    w.u32(a.profile.rate);
    w.u64(a.profile.frames_total);
    w.ramp(&a.profile.start_ramp);
    w.ramp(&a.profile.end_ramp);
    for measured in [a.profile.loudness_lufs, a.profile.peak] {
        w.u8(u8::from(measured.is_some()));
        w.f32(measured.unwrap_or(0.0));
    }
    let e = &a.edges;
    w.f32(e.duration);
    w.f32(e.tail_start);
    w.f32(e.body_db);
    w.f32(e.bass_body_db);
    w.profile(&e.head);
    w.profile(&e.tail);
    w.millis(&e.sections);
    w.millis(&e.phrases);
    w.millis(&e.bars);
    w.0
}

/// Unpacks an analysis. Returns `None` for anything that is not a complete
/// entry of the current version made with the same vocal detector.
pub fn decode(data: &[u8], vocal_id: u8) -> Option<TrackAnalysis> {
    let mut r = Reader { data, at: 0 };
    if r.take(3)? != MAGIC || r.u8()? != FORMAT_VERSION || r.u8()? != vocal_id {
        return None;
    }
    let rate = r.u32()?;
    if rate == 0 {
        return None;
    }
    let frames_total = r.u64()?;
    let start_ramp = r.ramp()?;
    let end_ramp = r.ramp()?;
    let mut measured = [None; 2];
    for slot in &mut measured {
        let present = r.u8()? != 0;
        let value = r.f32()?;
        *slot = present.then_some(value);
    }
    let [loudness_lufs, peak] = measured;
    let mut edges = TrackEdges { duration: r.f32()?, tail_start: r.f32()?, ..Default::default() };
    edges.body_db = r.f32()?;
    edges.bass_body_db = r.f32()?;
    edges.head = r.profile()?;
    edges.tail = r.profile()?;
    edges.sections = r.millis()?;
    edges.phrases = r.millis()?;
    edges.bars = r.millis()?;
    (r.at == data.len()).then_some(TrackAnalysis {
        profile: TrackProfile { rate, frames_total, start_ramp, end_ramp, gain_db: 0.0, loudness_lufs, peak },
        edges,
    })
}

/// Opens the analysis namespace of a store. Analyses are small, so by
/// default it has no size budget.
pub fn analysis_namespace(store: &Store, budget_bytes: Option<u64>) -> Namespace {
    store.namespace("analysis", FORMAT_VERSION as u32, budget_bytes)
}

/// Re-expresses a stored profile at another output rate.
fn at_rate(mut a: TrackAnalysis, out_rate: u32) -> TrackAnalysis {
    if a.profile.rate != out_rate {
        let frames = a.profile.frames_total as u128 * out_rate as u128 / a.profile.rate as u128;
        a.profile.frames_total = frames as u64;
        a.profile.rate = out_rate;
    }
    a
}

/// The stored analysis for `key`, if there is one, at `out_rate`.
pub fn stored(store: &Namespace, key: &str, out_rate: u32) -> Option<TrackAnalysis> {
    let vocal_id = crate::sweeter::analyze::default_vocal_estimator_id();
    store.get(key).and_then(|d| decode(&d, vocal_id)).map(|found| at_rate(found, out_rate))
}

/// Stores an analysis under `key` and hands back what a later
/// [`stored`] would give.
pub fn keep(store: &Namespace, key: &str, fresh: TrackAnalysis) -> TrackAnalysis {
    let vocal_id = crate::sweeter::analyze::default_vocal_estimator_id();
    let packed = encode(&fresh, vocal_id);
    store.put(key, &packed);
    decode(&packed, vocal_id).unwrap_or(fresh)
}

/// Returns the stored analysis for `key`, analysing `path` and storing the
/// result first if there is none.
pub fn analyze_cached(
    store: &Namespace,
    key: &str,
    path: &Path,
    out_rate: u32,
) -> Result<TrackAnalysis, DecodeError> {
    if let Some(found) = stored(store, key, out_rate) {
        return Ok(found);
    }
    let (profile, edges) = analyze_full(path, out_rate)?;
    Ok(keep(store, key, TrackAnalysis { profile, edges }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TrackAnalysis {
        let mut edges = TrackEdges { duration: 201.337, tail_start: 161.337, ..Default::default() };
        edges.body_db = -14.25;
        edges.bass_body_db = -20.5;
        for (k, p) in [&mut edges.head, &mut edges.tail].into_iter().enumerate() {
            p.level = (0..801).map(|i| -60.0 + i as f32 * 0.07).collect();
            p.bass_level = p.level.iter().map(|v| v - 6.0).collect();
            p.fast_level = p.level.clone();
            p.onset = (0..801).map(|i| (i % 7) as f32 * 0.1).collect();
            p.struck = (0..8000).map(|i| (i % 200) as f32 / 100.0).collect();
            p.kick = (0..8000).map(|i| (i % 100) as f32 / 100.0).collect();
            p.vocal = (0..801).map(|i| (i % 50) as f32 / 49.0).collect();
            p.beat_period = 0.5;
            p.beat_phase = 0.123;
            p.beat_confidence = 0.6;
            p.beats = (0..80).map(|i| 0.123 + i as f32 * 0.5).collect();
            p.key = 9;
            p.key_minor = k == 1;
            p.key_confidence = 0.4;
        }
        edges.bars = (0..20).map(|i| i as f32 * 2.0).collect();
        edges.phrases = (0..5).map(|i| i as f32 * 8.0).collect();
        edges.sections = vec![0.0, 16.0];
        let profile = TrackProfile {
            rate: 48_000,
            frames_total: 9_664_176,
            start_ramp: vec![RampPoint { db: -30.0, t: 0.1 }, RampPoint { db: -16.0, t: 1.4 }],
            end_ramp: vec![RampPoint { db: -16.0, t: 2.5 }],
            gain_db: 0.0,
            loudness_lufs: Some(-9.75),
            peak: Some(0.98),
        };
        TrackAnalysis { profile, edges }
    }

    fn close(a: &[f32], b: &[f32], tol: f32) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert!((x - y).abs() <= tol, "{x} vs {y}");
        }
    }

    #[test]
    fn round_trip_keeps_everything_within_its_step() {
        let a = sample();
        let packed = encode(&a, 3);
        assert!(packed.len() < 60_000, "{} bytes", packed.len());
        let b = decode(&packed, 3).expect("decodes");
        assert_eq!(b.profile.frames_total, a.profile.frames_total);
        assert_eq!((b.profile.loudness_lufs, b.profile.peak), (Some(-9.75), Some(0.98)));
        assert_eq!(b.profile.start_ramp.len(), 2);
        assert_eq!(b.profile.end_ramp[0].t, 2.5);
        assert_eq!(b.edges.duration, a.edges.duration);
        for (p, q) in [(&a.edges.head, &b.edges.head), (&a.edges.tail, &b.edges.tail)] {
            close(&p.level, &q.level, 0.0101);
            close(&p.vocal, &q.vocal, 0.0101);
            close(&p.struck, &q.struck, 0.004);
            close(&p.kick, &q.kick, 0.004);
            close(&p.beats, &q.beats, 0.0006);
            assert_eq!((p.key, p.key_minor), (q.key, q.key_minor));
            assert_eq!(p.beat_period, q.beat_period);
        }
        close(&a.edges.bars, &b.edges.bars, 0.0006);
        // Storing the stored form again changes nothing.
        assert_eq!(encode(&b, 3), packed);
    }

    #[test]
    fn rejects_other_versions_detectors_and_damage() {
        let packed = encode(&sample(), 3);
        assert!(decode(&packed, 4).is_none());
        let mut other = packed.clone();
        other[3] = FORMAT_VERSION + 1;
        assert!(decode(&other, 3).is_none());
        assert!(decode(&packed[..packed.len() - 1], 3).is_none());
        assert!(decode(&[], 3).is_none());
        // A count that claims more than the file holds.
        let mut huge = packed.clone();
        huge[17..21].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&huge, 3).is_none());
        let mut longer = packed;
        longer.push(0);
        assert!(decode(&longer, 3).is_none());
    }

    #[test]
    fn no_damage_makes_unpacking_fail_badly() {
        // The store's checksum keeps damage away from here; this is for
        // the day something gets past it. Whatever the bytes, the answer
        // is an analysis or none, promptly and without a huge allocation.
        let packed = encode(&sample(), 3);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..20_000 {
            let mut bytes = packed.clone();
            for _ in 0..1 + round % 4 {
                let at = (next() % bytes.len() as u64) as usize;
                match next() % 4 {
                    0 => bytes[at] = next() as u8,
                    1 => bytes[at] ^= 1 << (next() % 8),
                    2 => bytes.truncate(at),
                    _ => {
                        let end = (at + 4).min(bytes.len());
                        bytes[at..end].fill(0xff);
                    }
                }
                if bytes.is_empty() {
                    break;
                }
            }
            if let Some(found) = decode(&bytes, 3) {
                assert!(found.profile.rate > 0);
                let _ = at_rate(found, 48_000);
            }
        }
    }

    #[test]
    fn stored_frames_follow_the_output_rate() {
        let a = at_rate(sample(), 44_100);
        assert_eq!(a.profile.rate, 44_100);
        assert_eq!(a.profile.frames_total, 9_664_176 * 441 / 480);
    }
}
