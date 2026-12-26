//! Vocal presence from a small convolutional network over a log-mel
//! spectrogram.
//!
//! The network sees 64 mel bands (40-5000 Hz) every 256 samples at 11025 Hz
//! and gives one probability per eight frames (about 0.19 s), which is then
//! resampled to the 50 ms grid the planner works on.

use super::fft::Fft;
use super::vocal::VocalEstimator;

const RATE: f64 = 11025.0;
const FRAME: usize = 512;
const HOP: usize = 256;
const BANDS: usize = 64;
const STRIDE: usize = 8;

/// A (time, frequency, channel) block of activations.
struct Tensor {
    t: usize,
    f: usize,
    c: usize,
    data: Vec<f32>,
}

impl Tensor {
    fn new(t: usize, f: usize, c: usize) -> Self {
        Self { t, f, c, data: vec![0.0; t * f * c] }
    }
}

enum Conv {
    /// Weights ordered [out][in][time tap][frequency tap].
    Full { cin: usize, cout: usize, w: Vec<f32>, b: Vec<f32> },
    /// A 3x3 filter per channel followed by a channel mix.
    Separable { cin: usize, cout: usize, depth: Vec<f32>, point: Vec<f32>, b: Vec<f32> },
}

struct Layer {
    conv: Conv,
    pool: bool,
}

pub struct VocalNet {
    mean: Vec<f32>,
    std: Vec<f32>,
    layers: Vec<Layer>,
    head: usize,
    feat: usize,
    head1_w: Vec<f32>,
    head1_b: Vec<f32>,
    head2_w: Vec<f32>,
    head2_b: f32,
    mel: Vec<Vec<(usize, f32)>>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn u32(&mut self) -> Option<usize> {
        let b = self.bytes.get(self.at..self.at + 4)?;
        self.at += 4;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }

    fn floats(&mut self, n: usize) -> Option<Vec<f32>> {
        let b = self.bytes.get(self.at..self.at.checked_add(n.checked_mul(4)?)?)?;
        self.at += n * 4;
        Some(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
    }
}

fn mel_filters() -> Vec<Vec<(usize, f32)>> {
    let to_mel = |f: f64| 2595.0 * (1.0 + f / 700.0).log10();
    let to_hz = |m: f64| 700.0 * (10f64.powf(m / 2595.0) - 1.0);
    let (lo, hi) = (to_mel(40.0), to_mel(5000.0));
    let edges: Vec<f64> =
        (0..BANDS + 2).map(|i| to_hz(lo + (hi - lo) * i as f64 / (BANDS + 1) as f64)).collect();
    (0..BANDS)
        .map(|j| {
            let (a, c, b) = (edges[j], edges[j + 1], edges[j + 2]);
            (0..=FRAME / 2)
                .filter_map(|k| {
                    let f = k as f64 * RATE / FRAME as f64;
                    let w = ((f - a) / (c - a)).min((b - f) / (b - c));
                    (w > 0.0).then_some((k, w as f32))
                })
                .collect()
        })
        .collect()
}

impl VocalNet {
    /// Reads a network written by the training tools. Returns `None` when
    /// the data is not a complete network.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.get(..4)? != b"FVN1" {
            return None;
        }
        let mut r = Reader { bytes, at: 4 };
        let stem = r.u32()?;
        let n_blocks = r.u32()?;
        if stem == 0 || stem > 1024 || n_blocks == 0 || n_blocks > 3 {
            return None;
        }
        let mut chans = Vec::new();
        for _ in 0..n_blocks {
            let c = r.u32()?;
            if c == 0 || c > 1024 {
                return None;
            }
            chans.push(c);
        }
        let separable = r.u32()? != 0;
        let head = r.u32()?;
        if head == 0 || head > 1024 {
            return None;
        }
        let mean = r.floats(BANDS)?;
        let std = r.floats(BANDS)?;
        let mut layers = vec![Layer {
            conv: Conv::Full { cin: 1, cout: stem, w: r.floats(stem * 9)?, b: r.floats(stem)? },
            pool: true,
        }];
        let mut cin = stem;
        for (k, &cout) in chans.iter().enumerate() {
            let conv = if separable {
                Conv::Separable {
                    cin,
                    cout,
                    depth: r.floats(cin * 9)?,
                    point: r.floats(cout * cin)?,
                    b: r.floats(cout)?,
                }
            } else {
                Conv::Full { cin, cout, w: r.floats(cout * cin * 9)?, b: r.floats(cout)? }
            };
            layers.push(Layer { conv, pool: k + 1 < chans.len() });
            cin = cout;
        }
        let feat = 2 * cin;
        let head1_w = r.floats(head * feat * 3)?;
        let head1_b = r.floats(head)?;
        let head2_w = r.floats(head)?;
        let head2_b = r.floats(1)?[0];
        if r.at != bytes.len() || std.iter().any(|s| !(*s > 0.0)) {
            return None;
        }
        Some(Self { mean, std, layers, head, feat, head1_w, head1_b, head2_w, head2_b, mel: mel_filters() })
    }

    /// Standardised log-mel frames, as one (time, 64, 1) tensor.
    fn features(&self, x: &[f32]) -> Tensor {
        let n = if x.len() >= FRAME { (x.len() - FRAME) / HOP + 1 } else { 0 };
        let n = n / STRIDE * STRIDE;
        let mut out = Tensor::new(n, BANDS, 1);
        let mut fft = Fft::new(FRAME);
        let window: Vec<f64> = (0..FRAME)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (FRAME - 1) as f64).cos())
            .collect();
        for t in 0..n {
            let frame = &x[t * HOP..t * HOP + FRAME];
            for ((dst, s), w) in fft.input().iter_mut().zip(frame).zip(&window) {
                let s = if s.is_finite() { *s as f64 } else { 0.0 };
                *dst = s * w;
            }
            let power = fft.power();
            for (j, taps) in self.mel.iter().enumerate() {
                let e: f64 = taps.iter().map(|(k, w)| power[*k] * *w as f64).sum();
                let v = ((e + 1e-8).ln() as f32 - self.mean[j]) / self.std[j];
                out.data[t * BANDS + j] = v;
            }
        }
        out
    }

    /// 3x3 filtering with zeros beyond the edges, bias, and clipping at zero.
    fn conv(input: &Tensor, conv: &Conv) -> Tensor {
        let (t_n, f_n) = (input.t, input.f);
        match conv {
            Conv::Full { cin, cout, w, b } => {
                let mut out = Tensor::new(t_n, f_n, *cout);
                for t in 0..t_n {
                    for f in 0..f_n {
                        let o = (t * f_n + f) * cout;
                        let acc = &mut out.data[o..o + cout];
                        acc.copy_from_slice(b);
                        for dt in 0..3 {
                            let tt = t + dt;
                            if tt < 1 || tt > t_n {
                                continue;
                            }
                            for df in 0..3 {
                                let ff = f + df;
                                if ff < 1 || ff > f_n {
                                    continue;
                                }
                                let i = ((tt - 1) * f_n + (ff - 1)) * cin;
                                let src = &input.data[i..i + cin];
                                for (oc, a) in acc.iter_mut().enumerate() {
                                    let base = oc * cin * 9 + dt * 3 + df;
                                    let mut s = 0.0f32;
                                    for (ic, v) in src.iter().enumerate() {
                                        s += v * w[base + ic * 9];
                                    }
                                    *a += s;
                                }
                            }
                        }
                        for a in acc.iter_mut() {
                            *a = a.max(0.0);
                        }
                    }
                }
                out
            }
            Conv::Separable { cin, cout, depth, point, b } => {
                let mut mid = Tensor::new(t_n, f_n, *cin);
                for t in 0..t_n {
                    for f in 0..f_n {
                        let o = (t * f_n + f) * cin;
                        for dt in 0..3 {
                            let tt = t + dt;
                            if tt < 1 || tt > t_n {
                                continue;
                            }
                            for df in 0..3 {
                                let ff = f + df;
                                if ff < 1 || ff > f_n {
                                    continue;
                                }
                                let i = ((tt - 1) * f_n + (ff - 1)) * cin;
                                for c in 0..*cin {
                                    mid.data[o + c] += input.data[i + c] * depth[c * 9 + dt * 3 + df];
                                }
                            }
                        }
                    }
                }
                let mut out = Tensor::new(t_n, f_n, *cout);
                for (src, dst) in mid.data.chunks_exact(*cin).zip(out.data.chunks_exact_mut(*cout)) {
                    for (oc, d) in dst.iter_mut().enumerate() {
                        let row = &point[oc * cin..(oc + 1) * cin];
                        let s: f32 = row.iter().zip(src).map(|(w, v)| w * v).sum();
                        *d = (s + b[oc]).max(0.0);
                    }
                }
                out
            }
        }
    }

    /// Keeps the largest of every 2x2 patch.
    fn pool(input: &Tensor) -> Tensor {
        let (t_n, f_n, c) = (input.t / 2, input.f / 2, input.c);
        let mut out = Tensor::new(t_n, f_n, c);
        for t in 0..t_n {
            for f in 0..f_n {
                let o = (t * f_n + f) * c;
                for (dt, df) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    let i = ((2 * t + dt) * input.f + 2 * f + df) * c;
                    for k in 0..c {
                        let v = input.data[i + k];
                        if (dt, df) == (0, 0) || v > out.data[o + k] {
                            out.data[o + k] = v;
                        }
                    }
                }
            }
        }
        out
    }

    /// One probability per eight spectrogram frames.
    pub fn step_probabilities(&self, mono_11025: &[f32]) -> Vec<f32> {
        let mut x = self.features(mono_11025);
        if x.t == 0 {
            return Vec::new();
        }
        for layer in &self.layers {
            x = Self::conv(&x, &layer.conv);
            if layer.pool {
                x = Self::pool(&x);
            }
        }
        // Summarise each time step by the mean and the maximum over frequency.
        let (steps, c) = (x.t, x.c);
        let mut feats = vec![0.0f32; steps * self.feat];
        for t in 0..steps {
            for k in 0..c {
                let (mut sum, mut max) = (0.0f32, f32::MIN);
                for f in 0..x.f {
                    let v = x.data[(t * x.f + f) * c + k];
                    sum += v;
                    max = max.max(v);
                }
                feats[t * self.feat + k] = sum / x.f as f32;
                feats[t * self.feat + c + k] = max;
            }
        }
        let mut out = Vec::with_capacity(steps);
        let mut hidden = vec![0.0f32; self.head];
        for t in 0..steps {
            hidden.copy_from_slice(&self.head1_b);
            for dt in 0..3 {
                let tt = t + dt;
                if tt < 1 || tt > steps {
                    continue;
                }
                let src = &feats[(tt - 1) * self.feat..tt * self.feat];
                for (h, acc) in hidden.iter_mut().enumerate() {
                    let base = h * self.feat * 3 + dt;
                    let mut s = 0.0f32;
                    for (i, v) in src.iter().enumerate() {
                        s += v * self.head1_w[base + i * 3];
                    }
                    *acc += s;
                }
            }
            let z: f32 =
                hidden.iter().zip(&self.head2_w).map(|(h, w)| h.max(0.0) * w).sum::<f32>() + self.head2_b;
            out.push(1.0 / (1.0 + (-z).exp()));
        }
        out
    }
}

impl VocalEstimator for VocalNet {
    fn estimate(&self, mono_11025: &[f32]) -> Vec<f32> {
        let steps = self.step_probabilities(mono_11025);
        if steps.is_empty() {
            return Vec::new();
        }
        // Step j describes the audio around frame 8j; place it there and
        // interpolate onto the 50 ms grid, holding the ends.
        let m = ((mono_11025.len() as f64 / RATE) / 0.05).ceil() as usize;
        let first = HOP as f64 / RATE;
        let step = (STRIDE * HOP) as f64 / RATE;
        (0..m)
            .map(|i| {
                let x = ((i as f64 * 0.05 - first) / step).clamp(0.0, (steps.len() - 1) as f64);
                let lo = x.floor() as usize;
                let hi = (lo + 1).min(steps.len() - 1);
                let frac = (x - lo as f64) as f32;
                steps[lo] + frac * (steps[hi] - steps[lo])
            })
            .collect()
    }
}
