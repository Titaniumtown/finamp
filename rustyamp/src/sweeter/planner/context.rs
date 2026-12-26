//! Per-pair curves and levels that every plan evaluation reads.
//!
//! Outgoing curves are indexed by frames before the end of the outgoing
//! track (index 0 is the very end); incoming curves by frames from the start
//! of the incoming track.

use super::util::*;
use super::{Input, Settings};
use crate::sweeter::types::EdgeProfile;

/// Upper limit on the outgoing frame count, so a nonsensical duration cannot
/// ask for an enormous allocation. (Assumption: real tails are far shorter.)
const MAX_OUT_FRAMES: usize = 200_000;

pub(super) struct Context {
    /// Outgoing full-band power, track gain applied.
    pub out_pow: Vec<f32>,
    /// The same in dB, for wherever no fade changes it.
    pub out_db: Vec<f32>,
    /// Outgoing bass-band power.
    pub out_bass_pow: Vec<f32>,
    /// Outgoing rhythm presence, 0..1.
    pub out_rhythm: Vec<f32>,
    pub out_vocal: Vec<f32>,
    /// Outgoing fast-window power (falls back to the full-band power).
    pub out_fast_pow: Vec<f32>,
    /// 1 where the outgoing track's bass has dropped out although the track
    /// normally has bass.
    pub out_bass_gap: Vec<f32>,
    /// 1 where the outgoing track is calm: below its body level, no voice,
    /// no transients, bass still there.
    pub out_calm: Vec<f32>,
    /// How much real programme is still playing in the outgoing tail.
    pub out_presence: Vec<f32>,
    /// 1 where the outgoing level fell 3 dB or more over the last second.
    pub out_falling: Vec<f32>,

    pub in_pow: Vec<f32>,
    pub in_db: Vec<f32>,
    pub in_bass_pow: Vec<f32>,
    pub in_rhythm: Vec<f32>,
    pub in_vocal: Vec<f32>,
    pub in_fast_pow: Vec<f32>,
    /// 1 where the incoming track is still in its intro (bass not in yet, or
    /// before a late vocal entry), scaled by how bass-heavy the track is.
    pub in_introness: Vec<f32>,
    /// Step curve: 1 from the moment the incoming bass has entered.
    pub in_bass_entered: Vec<f32>,

    /// How bass-heavy the incoming track is, 0..1.
    pub in_bassiness: f32,
    /// Body loudness of each track as power, gain applied.
    pub out_loud_pow: f32,
    pub in_loud_pow: f32,
    pub out_loud_db: f32,
    pub in_loud_db: f32,
    /// Bass reference powers; 0 when the track has no usable bass.
    pub out_bass_ref: f32,
    pub in_bass_ref: f32,
    /// Below this the mix counts as silent.
    pub silence_db: f32,
    /// A power that is above that for certain.
    pub heard_pow: f32,
    /// Level the mix should hold while the outgoing track is ducked.
    pub quiet_db: f32,
    /// Trailing frames of the outgoing track that are near silent.
    pub out_tail_quiet_frames: i32,
    /// Leading frames of the incoming track that are near silent.
    pub in_lead_quiet_frames: i32,
    /// Frame at which the incoming track jumps in after a quiet lead-in, or -1.
    pub in_drop_index: i32,
    /// Above this the mix is too loud.
    pub ceiling_db: f32,
    /// Floor used when measuring how fast the mix level moves.
    pub slope_floor_db: f32,
    /// Both tracks are confidently rhythmic and bass-heavy, 0..1.
    pub rhythm_bass: f32,
    /// The same, scaled by how well the tempos agree as recorded.
    pub sync: f32,
    /// The same, scaled by how well the tempos agree after allowed stretch.
    pub matched: f32,
    /// Frames before the end of the outgoing track's last strong onset.
    pub out_last_hit: i32,
    /// Frame of the incoming track's first strong onset.
    pub in_first_hit: i32,
}

/// Tempo multiples the planner may match across.
pub(super) fn tempo_multiples(allow_thirds: bool) -> &'static [f32] {
    if allow_thirds {
        &[0.5, 2.0 / 3.0, 1.0, 1.5, 2.0]
    } else {
        &[0.5, 1.0, 2.0]
    }
}

/// Centred 21-frame box mean; edges use the samples that exist.
fn box_mean(src: &[f32]) -> Vec<f32> {
    let n = src.len();
    let mut prefix = Vec::with_capacity(n + 1);
    let mut acc = 0.0f64;
    prefix.push(acc);
    for &x in src {
        acc += x as f64;
        prefix.push(acc);
    }
    (0..n)
        .map(|i| {
            let lo = i.saturating_sub(10);
            let hi = (i + 10).min(n - 1);
            ((prefix[hi + 1] - prefix[lo]) / (hi + 1 - lo).max(1) as f64) as f32
        })
        .collect()
}

/// Smooths an onset curve and scales it to 0..1 by the 90th percentile of
/// the 30 s nearest the edge in question.
pub(super) fn rhythm_presence(src: &[f32], from_end: bool) -> Vec<f32> {
    let n = src.len();
    if n == 0 {
        return Vec::new();
    }
    let smooth = box_mean(src);
    let m = n.min(601);
    let mut window: Vec<f32> =
        if from_end { smooth[n - m..].to_vec() } else { smooth[..m].to_vec() };
    window.sort_by(|a, b| a.total_cmp(b));
    let reference = window[((m - 1) as f64 * 0.9) as usize];
    if reference > 1e-6 {
        smooth.iter().map(|&x| (x / reference).min(1.0)).collect()
    } else {
        vec![0.0; n]
    }
}

/// Time at which the bass comes in, judged from the bass-minus-full level
/// difference. Zero means from the start or unknown.
pub(super) fn bass_arrival(p: &EdgeProfile) -> f32 {
    let n = p.level.len().min(p.bass_level.len());
    if n < 400 {
        return 0.0;
    }
    let diff: Vec<f32> = (0..n).map(|i| p.bass_level[i] - p.level[i]).collect();
    let smooth = box_mean(&diff);
    let mut last: Vec<f32> = smooth[n - 300..].to_vec();
    last.sort_by(|a, b| a.total_cmp(b));
    let thr = last[150] - 4.0;
    match first_run(&smooth, thr, 40) {
        Some(start) => {
            let t = start as f32 * HOP;
            if t >= 1.0 {
                t
            } else {
                0.0
            }
        }
        None => 0.0,
    }
}

/// How spiky the raw onset curve is around each frame, 0..1.
fn spikiness(onset: &[f32]) -> Vec<f32> {
    let n = onset.len();
    let mut out = vec![1.0f32; n];
    let mut window: Vec<f32> = Vec::with_capacity(21);
    for k in 0..n {
        let lo = k.saturating_sub(10);
        let hi = (k + 10).min(n - 1);
        window.clear();
        window.extend_from_slice(&onset[lo..=hi]);
        window.sort_by(|a, b| a.total_cmp(b));
        let max = window[window.len() - 1];
        let median = window[window.len() / 2];
        if median > 1e-6 {
            out[k] = clamp01((max / median - 1.6) / 0.8);
        }
    }
    out
}

/// Index of the first strong, audible onset, searching at most 400 frames.
fn first_hit(pow: &[f32], rhythm: &[f32], loud_pow: f32) -> i32 {
    let mut k = 0usize;
    while k < 400 {
        if k + 1 >= pow.len() {
            break;
        }
        let on = rhythm.get(k).copied().unwrap_or(0.0);
        let pw = pow[k];
        if on > 0.0 && pw > 0.0 && on * clamp01((db(pw / loud_pow) + 20.0) / 20.0) >= 0.6 {
            break;
        }
        k += 1;
    }
    k as i32
}

pub(super) fn build(settings: &Settings, input: &Input) -> Context {
    let out = input.outgoing;
    let inc = input.incoming;
    let (g_out, g_in) = (input.out_gain_db, input.in_gain_db);
    let tail = &out.tail;
    let head = &inc.head;
    let (l_out, l_in) = (out.body_db, inc.body_db);
    let (x_out, x_in) = (out.bass_body_db, inc.bass_body_db);

    // Outgoing frame axis: frame i is i frames before the end of the track.
    let n_frac = (out.duration - out.tail_start) / HOP;
    let last = if n_frac > 1.0 { (n_frac as usize).min(MAX_OUT_FRAMES) } else { 1 };
    let n_out = last + 1;

    let out_rhythm_src = rhythm_presence(&tail.onset, true);
    let mut out_pow = Vec::with_capacity(n_out);
    let mut out_bass_pow = Vec::with_capacity(n_out);
    let mut out_rhythm = Vec::with_capacity(n_out);
    let mut out_vocal = Vec::with_capacity(n_out);
    let mut out_fast_pow = Vec::with_capacity(n_out);
    for i in 0..n_out {
        let x = n_frac - i as f32;
        let p = power(interp(&tail.level, x) + g_out);
        out_pow.push(p);
        out_bass_pow.push(power(interp(&tail.bass_level, x) + g_out));
        // With no onset curve this reads as -90, which later counts as "no beat".
        out_rhythm.push(interp(&out_rhythm_src, x));
        out_vocal.push(if tail.vocal.is_empty() { 0.0 } else { interp(&tail.vocal, x) });
        out_fast_pow.push(if tail.fast_level.is_empty() {
            p
        } else {
            power(interp(&tail.fast_level, x) + g_out)
        });
    }

    // Incoming curves are plain frame copies.
    let n_in = head.level.len();
    let in_rhythm_src = rhythm_presence(&head.onset, false);
    let mut in_pow = Vec::with_capacity(n_in);
    let mut in_bass_pow = Vec::with_capacity(n_in);
    let mut in_rhythm = Vec::with_capacity(n_in);
    let mut in_vocal = Vec::with_capacity(n_in);
    let mut in_fast_pow = Vec::with_capacity(n_in);
    for j in 0..n_in {
        let p = power(head.level[j] + g_in);
        in_pow.push(p);
        // Assumption: a bass curve shorter than the level curve reads as silent.
        in_bass_pow.push(power(head.bass_level.get(j).copied().unwrap_or(FLOOR_DB) + g_in));
        in_rhythm.push(in_rhythm_src.get(j).copied().unwrap_or(0.0));
        in_vocal.push(head.vocal.get(j).copied().unwrap_or(0.0));
        in_fast_pow.push(match head.fast_level.get(j) {
            Some(&c) => power(c + g_in),
            None => p,
        });
    }

    // Levels.
    let lo_g = l_out + g_out;
    let li_g = l_in + g_in;
    let out_loud_pow = power(lo_g);
    let in_loud_pow = power(li_g);
    let min_l = lo_g.min(li_g);
    let max_l = lo_g.max(li_g);
    let in_bassiness = clamp01(0.5 * (4.5 + (x_in - l_in)));
    let out_bassiness = clamp01(0.5 * ((x_out - l_out) + 4.5));

    // Quiet ends and the incoming "drop".
    let thr_sil = out_loud_pow.min(in_loud_pow) * 0.063;
    let mut out_tail_quiet_frames = 0i32;
    let mut idx = 1usize;
    while idx < n_out && out_pow[idx] < thr_sil {
        out_tail_quiet_frames = idx as i32;
        idx += 1;
    }
    let mut in_lead_quiet_frames = 0i32;
    for (j, &p) in in_pow.iter().enumerate() {
        if p >= thr_sil {
            break;
        }
        in_lead_quiet_frames = j as i32 + 1;
    }
    let mut in_drop_index = -1i32;
    if n_in > 23 {
        let lim = (n_in - 3).min(400);
        for k in 20..lim {
            let ahead = in_pow[k + 3];
            if ahead < 0.5 * in_loud_pow || in_pow[k - 3] >= ahead * 0.316 {
                continue;
            }
            let lead: f64 = in_pow[k - 20..=k - 4].iter().map(|&p| p as f64).sum::<f64>() / 17.0;
            if (lead as f32) < in_loud_pow * 0.316 {
                in_drop_index = k as i32;
                break;
            }
        }
    }

    // Bass missing, calm.
    let spk = spikiness(&tail.onset);
    let mut out_bass_gap = vec![0.0f32; n_out];
    let mut out_calm = vec![0.0f32; n_out];
    for i in 0..n_out {
        let x = n_frac - i as f32;
        let a = interp(&tail.level, x);
        let b = interp(&tail.bass_level, x);
        let below = l_out - a;
        if below < 30.0 {
            if settings.bass_gap_curve {
                out_bass_gap[i] = out_bassiness * clamp01(((x_out - b) - below - 6.0) / 6.0);
            }
            if !spk.is_empty() {
                out_calm[i] = clamp01((below - 3.0) / 6.0)
                    * (1.0 - out_vocal[i])
                    * (1.0 - interp(&spk, x))
                    * (1.0 - out_bass_gap[i]);
            }
        }
    }

    // Presence of real programme in the tail.
    let mut prefix = Vec::with_capacity(n_out + 1);
    let mut acc = 0.0f64;
    prefix.push(acc);
    for &p in &out_pow {
        acc += p as f64;
        prefix.push(acc);
    }
    let mean = |a: usize, b: usize| ((prefix[b] - prefix[a]) / (b - a) as f64) as f32;
    let loud_db = db_floor(out_loud_pow);
    let mut out_presence = vec![0.0f32; n_out];
    for i in 0..n_out {
        let x = out_pow[i];
        let sustain = if i <= 10 {
            1.0
        } else {
            let near = db_floor(mean(i - 10, (i + 10).min(n_out)));
            let later = db_floor(mean(i.saturating_sub(70), i - 10));
            if near <= FLOOR_DB && later <= FLOOR_DB {
                1.0
            } else {
                clamp01(1.0 - ((near - later) - 2.0) / 6.0)
            }
        };
        let x_db = db_floor(x);
        let (mut g, q) = if loud_db <= FLOOR_DB && x_db <= FLOOR_DB {
            (1.0, 0.0)
        } else {
            let d = loud_db - x_db;
            let g = clamp01((30.0 - d) / 10.0);
            (g, sustain * g * clamp01((d - 6.0) / 6.0))
        };
        let e1 = (i + 10).min(n_out);
        let e2 = (i + 210).min(n_out);
        let before = if e2 > e1 { mean(e1, e2) } else { 0.0 };
        if e2 > e1 && before > 1e-12 {
            if x / before < 1.0 {
                g *= x / before;
            }
        } else {
            g = 0.0;
        }
        out_presence[i] = q.max(g).max((x / out_loud_pow).min(1.0));
    }

    let mut out_falling = vec![0.0f32; n_out];
    if n_out > 20 {
        for k in 0..n_out - 20 {
            out_falling[k] = clamp01((db_floor(out_pow[k + 20]) - db_floor(out_pow[k])) / 3.0);
        }
    }

    // Incoming intro markers.
    let n_bass = head.bass_level.len();
    let mut in_bass_entered = vec![0.0f32; n_bass];
    if head.beat_period > 0.0 {
        let t_bass = bass_arrival(head);
        for (j, v) in in_bass_entered.iter_mut().enumerate() {
            *v = if (j as f32 * HOP) < t_bass { 0.0 } else { 1.0 };
        }
    }
    let mut in_introness: Vec<f32> = head
        .bass_level
        .iter()
        .map(|&b| in_bassiness * clamp01(((x_in - b) - 3.0) / 6.0))
        .collect();
    if settings.pre_vocal_anchor && !head.vocal.is_empty() {
        let mut run = 0usize;
        let mut start = 0usize;
        for (j, &v) in head.vocal.iter().enumerate() {
            if v < 0.95 {
                run = 0;
                continue;
            }
            if run == 0 {
                start = j;
            }
            run += 1;
            if run < 40 || start == 0 {
                // A voice held from the very first frame is not an entry.
                continue;
            }
            let t_vocal = start as f32 * HOP;
            if t_vocal >= 4.0 {
                for (j, v) in in_introness.iter_mut().enumerate() {
                    *v = v.max(in_bassiness * clamp01(2.0 * (t_vocal - j as f32 * HOP)));
                }
            }
            break;
        }
    }

    // Rhythm compatibility.
    let conf = head.beat_confidence.min(tail.beat_confidence);
    let rhythm_bass = clamp01(conf / 0.4) * in_bassiness.min(out_bassiness);
    let mut sync = 0.0;
    let mut matched = 0.0;
    if tail.beat_period > 0.0 && head.beat_period > 0.0 {
        let mut mis = 1.0f32;
        for &m in tempo_multiples(settings.allow_tempo_multiples) {
            mis = mis.min((m * head.beat_period / tail.beat_period - 1.0).abs());
        }
        sync = rhythm_bass * clamp01(1.0 - (mis - 0.005) / 0.015);
        let mut mis2 = mis;
        if conf >= 0.2 {
            mis2 = mis - settings.max_stretch;
        }
        matched = if mis2 <= 0.0 {
            rhythm_bass
        } else {
            rhythm_bass * clamp01(1.0 - (mis2 - 0.005) / 0.015)
        };
    }

    let out_last_hit = first_hit(&out_pow, &out_rhythm, out_loud_pow);
    let in_first_hit = first_hit(&in_pow, &in_rhythm, in_loud_pow);

    let silence_db = min_l - settings.silence_margin_db;
    Context {
        out_db: out_pow.iter().map(|&p| db_floor(p)).collect(),
        in_db: in_pow.iter().map(|&p| db_floor(p)).collect(),
        out_pow,
        out_bass_pow,
        out_rhythm,
        out_vocal,
        out_fast_pow,
        out_bass_gap,
        out_calm,
        out_presence,
        out_falling,
        in_pow,
        in_bass_pow,
        in_rhythm,
        in_vocal,
        in_fast_pow,
        in_introness,
        in_bass_entered,
        in_bassiness,
        out_loud_pow,
        in_loud_pow,
        out_loud_db: db_floor(out_loud_pow),
        in_loud_db: db_floor(in_loud_pow),
        out_bass_ref: if x_out > l_out - 20.0 { power(x_out + g_out) } else { 0.0 },
        in_bass_ref: if x_in > l_in - 20.0 { power(x_in + g_in) } else { 0.0 },
        silence_db,
        heard_pow: 1.01 * power(silence_db),
        quiet_db: min_l - settings.quiet_margin_db,
        out_tail_quiet_frames,
        in_lead_quiet_frames,
        in_drop_index,
        ceiling_db: max_l + 2.0,
        slope_floor_db: min_l - settings.silence_margin_db - 10.0,
        rhythm_bass,
        sync,
        matched,
        out_last_hit,
        in_first_hit,
    }
}
