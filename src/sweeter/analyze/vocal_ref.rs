//! Development-only vocal estimator that runs a reference network whose
//! parameters are read from a file at run time.
//!
//! The parameter file is not part of this project and must not be shipped
//! with it. This exists so development builds can be compared like for like
//! with the reference player until the project has its own trained network.
//! It is compiled only with the `dev-reference-vocal` feature.

use super::fft::Fft;
use super::vocal::VocalEstimator;

const RATE: f64 = 11025.0;
const FRAME: usize = 512;
const HOP: usize = 256;
const BANDS: usize = 64;
/// Frames repeated before the first and after the last real frame.
const PAD: usize = 34;

struct ConvLayer {
    cin: usize,
    cout: usize,
    /// Ordered [tap][in][out], taps counted time first.
    w: Vec<f32>,
    b: Vec<f32>,
}

pub struct ReferenceVocalNet {
    mean: Vec<f32>,
    std: Vec<f32>,
    convs: Vec<ConvLayer>,
    dense1_w: Vec<f32>,
    dense1_b: Vec<f32>,
    dense2_w: Vec<f32>,
    dense2_b: f32,
    mel: Vec<Vec<(usize, f32)>>,
}

/// Reads `len` little-endian floats, advancing `at`.
fn table(bytes: &[u8], at: &mut usize, len: usize) -> Option<Vec<f32>> {
    let end = at.checked_add(len.checked_mul(4)?)?;
    let chunk = bytes.get(*at..end)?;
    *at = end;
    let data: Vec<f32> =
        chunk.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    data.iter().all(|x| x.is_finite()).then_some(data)
}

/// Reorders filter weights from [out][in][tap] to [tap][in][out], so the
/// innermost loop runs over outputs that sit next to each other in memory.
fn by_tap(w: &[f32], cin: usize, cout: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; w.len()];
    for oc in 0..cout {
        for ic in 0..cin {
            for tap in 0..9 {
                out[(tap * cin + ic) * cout + oc] = w[(oc * cin + ic) * 9 + tap];
            }
        }
    }
    out
}

fn mel_filters() -> Vec<Vec<(usize, f32)>> {
    let edges: Vec<f64> = (0..BANDS + 2)
        .map(|i| {
            let m = 62.62689886488676 + i as f64 * 2300.838937768232 / 65.0;
            700.0 * (10f64.powf(m / 2595.0) - 1.0)
        })
        .collect();
    (0..BANDS)
        .map(|j| {
            let (lo, ctr, hi) = (edges[j], edges[j + 1], edges[j + 2]);
            (0..=FRAME / 2)
                .filter_map(|k| {
                    let f = k as f64 * RATE / FRAME as f64;
                    let w = ((f - lo) / (ctr - lo)).min((hi - f) / (hi - ctr));
                    (w > 0.0).then_some((k, w as f32))
                })
                .collect()
        })
        .collect()
}

impl ReferenceVocalNet {
    /// Reads the parameter file: the magic `FVR1` followed by every table
    /// as little-endian floats (band means, band deviations, then weights
    /// and biases of the four filter layers and the two dense layers).
    /// Returns `None` if it is missing or not in that shape.
    pub fn from_file(path: &std::path::Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.get(..4)? != b"FVR1" {
            return None;
        }
        let mut at = 4;
        let mean = table(&bytes, &mut at, BANDS)?;
        let std = table(&bytes, &mut at, BANDS)?;
        if std.iter().any(|s| *s <= 0.0) {
            return None;
        }
        let mut convs = Vec::new();
        for (cin, cout) in [(1usize, 16usize), (16, 32), (32, 32), (32, 64)] {
            let w = table(&bytes, &mut at, cout * cin * 9)?;
            let b = table(&bytes, &mut at, cout)?;
            convs.push(ConvLayer { cin, cout, w: by_tap(&w, cin, cout), b });
        }
        let dense1_w = table(&bytes, &mut at, 64 * 128)?;
        let dense1_b = table(&bytes, &mut at, 64)?;
        let dense2_w = table(&bytes, &mut at, 64)?;
        let dense2_b = table(&bytes, &mut at, 1)?[0];
        if at != bytes.len() {
            return None;
        }
        Some(Self { mean, std, convs, dense1_w, dense1_b, dense2_w, dense2_b, mel: mel_filters() })
    }

    /// Standardised log-mel frames, `frames x 64`.
    fn features(&self, x: &[f32]) -> (usize, Vec<f32>) {
        let n = if x.len() >= FRAME { (x.len() - FRAME) / HOP + 1 } else { 0 };
        let mut out = vec![0.0f32; n * BANDS];
        let mut fft = Fft::new(FRAME);
        let window: Vec<f64> = (0..FRAME)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (FRAME - 1) as f64).cos())
            .collect();
        for t in 0..n {
            for ((dst, s), w) in fft.input().iter_mut().zip(&x[t * HOP..t * HOP + FRAME]).zip(&window) {
                *dst = if s.is_finite() { *s as f64 * w } else { 0.0 };
            }
            let power = fft.power();
            for (j, taps) in self.mel.iter().enumerate() {
                let e: f32 = taps.iter().map(|(k, w)| power[*k] as f32 * *w).sum();
                out[t * BANDS + j] = ((e + 1e-8).ln() - self.mean[j]) / self.std[j];
            }
        }
        (n, out)
    }

    /// One output row (all frequencies at one time step) of a filter layer.
    fn conv_row(layer: &ConvLayer, input: &[f32], t: usize, f_n: usize, row: &mut [f32]) {
        let (cin, cout) = (layer.cin, layer.cout);
        for (f, acc) in row.chunks_exact_mut(cout).enumerate() {
            acc.copy_from_slice(&layer.b);
            for dt in 0..3 {
                for df in 0..3 {
                    let ff = f + df;
                    if ff < 1 || ff > f_n {
                        continue;
                    }
                    let i = ((t + dt) * f_n + ff - 1) * cin;
                    let weights = &layer.w[(dt * 3 + df) * cin * cout..(dt * 3 + df + 1) * cin * cout];
                    for (v, w) in input[i..i + cin].iter().zip(weights.chunks_exact(cout)) {
                        // Most activations are zero after clipping; skip them.
                        if *v != 0.0 {
                            for (a, w) in acc.iter_mut().zip(w) {
                                *a += v * w;
                            }
                        }
                    }
                }
            }
            for a in acc.iter_mut() {
                *a = a.max(0.0);
            }
        }
    }

    /// 3x3 filtering with no padding in time and zeros beyond the frequency
    /// edges, then clipping at zero. Returns the new time length. Rows are
    /// shared out over a few threads.
    fn conv(layer: &ConvLayer, input: &[f32], t_n: usize, f_n: usize) -> (usize, Vec<f32>) {
        let t_out = t_n.saturating_sub(2);
        let row_len = f_n * layer.cout;
        let mut out = vec![0.0f32; t_out * row_len];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
        let rows_per = t_out.div_ceil(threads).max(16);
        std::thread::scope(|scope| {
            for (k, part) in out.chunks_mut(rows_per * row_len).enumerate() {
                scope.spawn(move || {
                    for (r, row) in part.chunks_exact_mut(row_len).enumerate() {
                        Self::conv_row(layer, input, k * rows_per + r, f_n, row);
                    }
                });
            }
        });
        (t_out, out)
    }

    fn pool(input: &[f32], t_n: usize, f_n: usize, c: usize) -> (usize, usize, Vec<f32>) {
        let (t_out, f_out) = (t_n / 2, f_n / 2);
        let mut out = vec![f32::MIN; t_out * f_out * c];
        for t in 0..t_out {
            for f in 0..f_out {
                for (dt, df) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    let i = ((2 * t + dt) * f_n + 2 * f + df) * c;
                    let o = (t * f_out + f) * c;
                    for k in 0..c {
                        out[o + k] = out[o + k].max(input[i + k]);
                    }
                }
            }
        }
        (t_out, f_out, out)
    }

    /// One probability per eight spectrogram frames.
    pub fn step_probabilities(&self, mono_11025: &[f32]) -> Vec<f32> {
        let (n, feats) = self.features(mono_11025);
        if n < 69 {
            return Vec::new();
        }
        // Repeat the first and last frame so the edges get full context.
        let mut t_n = n + 2 * PAD;
        let mut x = Vec::with_capacity(t_n * BANDS);
        for p in 0..t_n {
            let src = p.saturating_sub(PAD).min(n - 1);
            x.extend_from_slice(&feats[src * BANDS..(src + 1) * BANDS]);
        }
        let mut f_n = BANDS;
        for (i, layer) in self.convs.iter().enumerate() {
            let (t_new, y) = Self::conv(layer, &x, t_n, f_n);
            t_n = t_new;
            x = y;
            if i < 3 {
                let (t_new, f_new, y) = Self::pool(&x, t_n, f_n, layer.cout);
                t_n = t_new;
                f_n = f_new;
                x = y;
            }
        }
        let c = 64;
        let mut out = Vec::new();
        let mut g = vec![0.0f32; 2 * c];
        let mut j = 0usize;
        while j + 4 <= t_n && 8 * j < n {
            for k in 0..c {
                let (mut sum, mut max) = (0.0f32, -1e30f32);
                for t in j..j + 4 {
                    for f in 0..f_n {
                        let v = x[(t * f_n + f) * c + k];
                        sum += v;
                        max = max.max(v);
                    }
                }
                g[k] = sum / (4 * f_n) as f32;
                g[c + k] = max;
            }
            let mut z = self.dense2_b;
            for h in 0..64 {
                let row = &self.dense1_w[h * 128..(h + 1) * 128];
                let a: f32 = row.iter().zip(&g).map(|(w, v)| w * v).sum::<f32>() + self.dense1_b[h];
                z += a.max(0.0) * self.dense2_w[h];
            }
            out.push(1.0 / (1.0 + (-z).exp()));
            j += 1;
        }
        out
    }
}

impl VocalEstimator for ReferenceVocalNet {
    fn estimate(&self, mono_11025: &[f32]) -> Vec<f32> {
        let steps = self.step_probabilities(mono_11025);
        if steps.is_empty() {
            return Vec::new();
        }
        let n = steps.len();
        let m = ((mono_11025.len() as f64 / RATE) / 0.05f32 as f64).ceil() as usize;
        (0..m)
            .map(|i| {
                let x = ((i as f32 * 0.05f32) as f64 - 256.0 / RATE) / (2048.0 / RATE);
                let (lo, frac) = if x < 0.0 {
                    (0, 0.0)
                } else if x > (n - 1) as f64 {
                    (n - 1, 0.0)
                } else {
                    (x.floor() as usize, x - x.floor())
                };
                let hi = (lo + 1).min(n - 1);
                steps[lo] + frac as f32 * (steps[hi] - steps[lo])
            })
            .collect()
    }
}
