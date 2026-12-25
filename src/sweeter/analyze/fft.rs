//! Small helpers shared by the spectral analyses: a real FFT that returns
//! power spectra, a mel filterbank, and rounding.

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use std::sync::Arc;

/// Rounds half away from zero and converts to an integer.
pub(crate) fn lround(x: f64) -> i64 {
    x.round() as i64
}

/// Forward real FFT of a fixed size that hands back the power spectrum.
pub(crate) struct Fft {
    plan: Arc<dyn RealToComplex<f64>>,
    input: Vec<f64>,
    output: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
    power: Vec<f64>,
}

impl Fft {
    pub fn new(n: usize) -> Self {
        let plan = RealFftPlanner::<f64>::new().plan_fft_forward(n);
        let input = plan.make_input_vec();
        let output = plan.make_output_vec();
        let scratch = plan.make_scratch_vec();
        let power = vec![0.0; n / 2 + 1];
        Self { plan, input, output, scratch, power }
    }

    /// The time-domain frame to fill before calling [`Fft::power`].
    pub fn input(&mut self) -> &mut [f64] {
        &mut self.input
    }

    /// Transforms the current input frame (its contents are destroyed) and
    /// returns `|X_k|^2` for bins `0..=n/2`.
    pub fn power(&mut self) -> &[f64] {
        let ok = self
            .plan
            .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
            .is_ok();
        if ok {
            for (p, c) in self.power.iter_mut().zip(&self.output) {
                *p = c.norm_sqr();
            }
        } else {
            self.power.fill(0.0);
        }
        &self.power
    }
}

const MEL_LOG_STEP: f64 = 0.06875177742094912;

fn hz_to_mel(f: f64) -> f64 {
    if f < 1000.0 {
        3.0 * f / 200.0
    } else {
        15.0 + (f / 1000.0).ln() / MEL_LOG_STEP
    }
}

fn mel_to_hz(m: f64) -> f64 {
    if m < 15.0 {
        200.0 * m / 3.0
    } else {
        1000.0 * ((m - 15.0) * MEL_LOG_STEP).exp()
    }
}

/// Triangular, area-normalised mel filters covering 0 Hz to half the sample
/// rate. Each filter keeps only its non-zero stretch of bins.
pub(crate) struct MelBank {
    filters: Vec<(usize, Vec<f32>)>,
}

impl MelBank {
    pub fn new(n_filters: usize, n_fft: usize, fs: f64) -> Self {
        let top = hz_to_mel(fs / 2.0);
        let edges: Vec<f64> = (0..n_filters + 2)
            .map(|i| mel_to_hz(i as f64 * top / (n_filters + 1) as f64))
            .collect();
        let bins = n_fft / 2 + 1;
        let mut filters = Vec::with_capacity(n_filters);
        for j in 0..n_filters {
            let (lo, ctr, hi) = (edges[j], edges[j + 1], edges[j + 2]);
            let mut first = 0usize;
            let mut weights: Vec<f32> = Vec::new();
            for k in 0..bins {
                let f = k as f64 * fs / n_fft as f64;
                let w = ((hi - f) / (hi - ctr)).min((f - lo) / (ctr - lo)).max(0.0) * 2.0
                    / (hi - lo);
                let w = if w.is_finite() { w as f32 } else { 0.0 };
                if w > 0.0 {
                    if weights.is_empty() {
                        first = k;
                    }
                    // Keep the stretch contiguous.
                    while first + weights.len() < k {
                        weights.push(0.0);
                    }
                    weights.push(w);
                }
            }
            filters.push((first, weights));
        }
        Self { filters }
    }

    /// Weighted sum of a power spectrum under filter `j`.
    pub fn energy(&self, j: usize, power: &[f64]) -> f64 {
        let (first, weights) = &self.filters[j];
        weights
            .iter()
            .zip(&power[*first..])
            .map(|(w, p)| *w as f64 * *p)
            .sum()
    }
}
