//! Per-track edge analysis: what the first and last part of a track sound
//! like (levels, onsets, tempo, beats, key, vocals) and where its bars,
//! phrases and sections fall. The planner uses this to decide how two
//! tracks should meet.

mod beat;
mod feed;
mod fft;
mod key;
mod profile;
mod structure;
mod vocal;
mod vocal_net;
#[cfg(feature = "dev-reference-vocal")]
mod vocal_ref;

#[cfg(test)]
mod tests;

pub use feed::{Downsampler, EdgeCollector};
pub use vocal::{HeuristicVocalEstimator, VocalEstimator};
pub use vocal_net::VocalNet;
#[cfg(feature = "dev-reference-vocal")]
pub use vocal_ref::ReferenceVocalNet;

/// Identifies the estimator [`default_vocal_estimator`] returns, for
/// telling stored analyses apart: 0 heuristic, 1 development reference.
pub fn default_vocal_estimator_id() -> u8 {
    #[cfg(feature = "dev-reference-vocal")]
    if std::env::var_os("RUSTYAMP_VOCAL_REFERENCE").is_some() {
        let net = default_vocal_estimator() as *const (dyn VocalEstimator + Sync) as *const u8;
        let plain = &HeuristicVocalEstimator as *const HeuristicVocalEstimator as *const u8;
        if net != plain {
            return 1;
        }
    }
    0
}

/// The vocal estimator used when none is given.
///
/// Development builds with the `dev-reference-vocal` feature use the
/// reference network when `RUSTYAMP_VOCAL_REFERENCE` names its parameter file.
/// Everything else gets the built-in heuristic.
pub fn default_vocal_estimator() -> &'static (dyn VocalEstimator + Sync) {
    #[cfg(feature = "dev-reference-vocal")]
    {
        static NET: std::sync::OnceLock<Option<ReferenceVocalNet>> = std::sync::OnceLock::new();
        let net = NET.get_or_init(|| {
            std::env::var_os("RUSTYAMP_VOCAL_REFERENCE")
                .and_then(|p| ReferenceVocalNet::from_file(std::path::Path::new(&p)))
        });
        if let Some(net) = net {
            return net;
        }
    }
    &HeuristicVocalEstimator
}

use crate::sweeter::types::{EdgeProfile, TrackEdges, ANALYSIS_RATE, LEVEL_FLOOR_DB};
use profile::EdgeAnalysis;
use std::borrow::Cow;

/// Longest stretch of each end that is profiled: 40 s.
const PROFILE_SAMPLES: usize = 441_000;
/// Stretch of each end searched for tempo and beats: 30 s.
const BEAT_SAMPLES: usize = 330_750;
/// Samples larger than this are treated as this, to keep the maths finite.
const SAMPLE_LIMIT: f32 = 1.0e4;

/// Replaces non-finite samples with silence and limits absurd values.
/// Normal audio is passed through without copying.
fn sanitize(x: &[f32]) -> Cow<'_, [f32]> {
    if x.iter().all(|v| v.is_finite() && v.abs() <= SAMPLE_LIMIT) {
        Cow::Borrowed(x)
    } else {
        Cow::Owned(
            x.iter()
                .map(|v| if v.is_finite() { v.clamp(-SAMPLE_LIMIT, SAMPLE_LIMIT) } else { 0.0 })
                .collect(),
        )
    }
}

/// Analyses both ends of a track.
///
/// `head` holds the start of the track and `tail` its end (up to a minute
/// each, mono, 11025 Hz); `total_samples` is the length of the whole track
/// at that rate. Returns the default (unusable) result when either buffer
/// is empty.
pub fn analyze_edges(head: &[f32], tail: &[f32], total_samples: u64) -> TrackEdges {
    analyze_edges_with(head, tail, total_samples, default_vocal_estimator())
}

/// Like [`analyze_edges`] with a chosen vocal estimator.
pub fn analyze_edges_with(
    head: &[f32],
    tail: &[f32],
    total_samples: u64,
    vocal: &dyn VocalEstimator,
) -> TrackEdges {
    let mut edges = TrackEdges::default();
    if head.is_empty() || tail.is_empty() {
        return edges;
    }
    let head = sanitize(head);
    let tail = sanitize(tail);
    let (head, tail) = (&head[..], &tail[..]);

    // Profile the first 40 s of the head and the last 40 s of the tail;
    // look for beats in the outer 30 s of each.
    let n1 = head.len().min(PROFILE_SAMPLES);
    let n2 = tail.len().min(PROFILE_SAMPLES);
    let tail_cut = &tail[tail.len() - n2..];
    let mut head_an = EdgeAnalysis::new(&head[..n1], 0, Some(n1.min(BEAT_SAMPLES)), vocal);
    let mut tail_an = EdgeAnalysis::new(tail_cut, n2.saturating_sub(BEAT_SAMPLES), None, vocal);
    let head_period = head_an.find_beats(0.0);
    let tail_period = tail_an.find_beats(0.0);

    edges.duration = total_samples as f32 / ANALYSIS_RATE as f32;
    edges.tail_start = total_samples.saturating_sub(n2 as u64) as f32 / ANALYSIS_RATE as f32;

    // If the two ends disagree by a 4:3 or 3:4 ratio, one of them probably
    // locked onto a triplet feel: retry it with the other's tempo as a hint.
    if head_period > 0.0 && tail_period > 0.0 {
        let mut r = tail_period as f64 / head_period as f64;
        while r >= 1.414214 {
            r /= 2.0;
        }
        while r < 0.7071068 {
            r *= 2.0;
        }
        if (r / 1.333333 - 1.0).abs() <= 0.03 {
            let retry = head_an.beats_with(tail_period);
            if retry.period > 0.0 {
                head_an.store(retry);
            }
        } else if (r / 0.75 - 1.0).abs() <= 0.03 {
            let retry = tail_an.beats_with(head_period);
            if retry.period > 0.0 {
                tail_an.store(retry);
            }
        }
    }
    edges.head = head_an.profile;
    edges.tail = tail_an.profile;

    let (body, bass_body) = body_levels(&edges.head, &edges.tail);
    edges.body_db = body;
    edges.bass_body_db = bass_body;

    // Key and structure look at the whole buffers, not just the 40 s cut.
    for (profile, buf) in [(&mut edges.head, head), (&mut edges.tail, tail)] {
        let (pc, minor, confidence) = key::find_key(buf, ANALYSIS_RATE);
        profile.key = pc;
        profile.key_minor = minor;
        profile.key_confidence = confidence;
    }
    add_structure(&mut edges, head, tail);
    edges
}

/// Value below which 90 % of the samples fall.
fn percentile_90(mut v: Vec<f32>) -> f32 {
    if v.is_empty() {
        return LEVEL_FLOOR_DB;
    }
    let n = v.len();
    let k = (((n - 1) as f64 * (0.9f32 as f64)) as usize).min(n - 1);
    *v.select_nth_unstable_by(k, |a, b| a.total_cmp(b)).1
}

/// Loudness of the body of the track, full band and bass: taken from the
/// 30 s of level curve nearest each end.
fn body_levels(head: &EdgeProfile, tail: &EdgeProfile) -> (f32, f32) {
    let gather = |h: &[f32], t: &[f32]| {
        let mut v = h[..h.len().min(600)].to_vec();
        v.extend_from_slice(&t[t.len() - t.len().min(600)..]);
        v
    };
    (
        percentile_90(gather(&head.level, &tail.level)),
        percentile_90(gather(&head.bass_level, &tail.bass_level)),
    )
}

/// Fills in bars, phrases and sections (track time) from both ends.
fn add_structure(edges: &mut TrackEdges, head: &[f32], tail: &[f32]) {
    edges.bars.clear();
    edges.phrases.clear();
    edges.sections.clear();

    let append = |edges: &mut TrackEdges, s: structure::Structure, offset: f32| {
        edges.bars.extend(s.bars.iter().map(|t| t + offset));
        edges.phrases.extend(s.phrases.iter().map(|t| t + offset));
        edges.sections.extend(s.sections.iter().map(|t| t + offset));
    };

    if !head.is_empty() {
        let s = structure::find_structure(
            head,
            ANALYSIS_RATE,
            edges.head.beat_period,
            edges.head.beat_phase,
        );
        append(edges, s, 0.0);
    }
    let period = edges.tail.beat_period;
    if !tail.is_empty() && period > 0.0 {
        // The tail grid was measured on the 40 s cut; re-express its phase
        // relative to the start of the whole tail buffer.
        let tail_start = (edges.duration - tail.len() as f32 / ANALYSIS_RATE as f32).max(0.0);
        let mut phase = ((edges.tail_start + edges.tail.beat_phase) - tail_start) % period;
        if phase < 0.0 {
            phase += period;
        }
        let s = structure::find_structure(tail, ANALYSIS_RATE, period, phase);
        append(edges, s, tail_start);
    }
    structure::merge_times(&mut edges.bars);
    structure::merge_times(&mut edges.phrases);
    structure::merge_times(&mut edges.sections);
}

/// Beats that coincide with something being struck (a drum hit or other
/// sharp attack), as opposed to beats that are only implied by the grid.
/// Times are relative to the profiled buffer, like `profile.beats`.
pub fn struck_beats(profile: &EdgeProfile) -> Vec<f32> {
    let curve = &profile.struck;
    if profile.beats.is_empty() || curve.is_empty() {
        return Vec::new();
    }
    let last = curve.len() as i64 - 1;
    let strengths: Vec<f32> = profile
        .beats
        .iter()
        .map(|&b| {
            // Strongest value within 40 ms of the beat.
            let lo = (((b - 0.04) / 0.005).floor() as i64).max(0);
            let hi = (((b + 0.04) / 0.005).ceil() as i64).min(last);
            let mut m = 0.0f32;
            for i in lo..=hi {
                m = m.max(curve[i as usize]);
            }
            m
        })
        .collect();
    let mut sorted = strengths.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let reference = sorted[(3 * sorted.len() / 4).min(sorted.len() - 1)];
    let thr = reference / 3.0;
    profile
        .beats
        .iter()
        .zip(&strengths)
        .filter(|(_, &s)| s >= thr && s > 0.05)
        .map(|(&b, _)| b)
        .collect()
}
