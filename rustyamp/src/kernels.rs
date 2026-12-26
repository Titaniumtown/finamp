//! Hand-written kernels for the plain sample loops on the playback path:
//! AVX2 on x86-64 (chosen at run time), NEON on AArch64, and plain code
//! elsewhere and for what does not fill a whole vector.
//!
//! Every form of a kernel gives the same result to the last bit, so which
//! one runs never shows in the audio.
#![allow(unsafe_op_in_unsafe_fn)]

/// The largest magnitude in `buf`; values that are not numbers are passed
/// over. Zero for an empty slice.
pub fn peak(buf: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just found.
        return unsafe { x86::peak(buf) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of AArch64.
    return unsafe { arm::peak(buf) };
    #[allow(unreachable_code)]
    plain::peak(buf)
}

/// Float samples to 16-bit: full scale is 32768, rounded to the nearest
/// whole number (halves to the even one), limited to what 16 bits hold.
/// Exact for audio that came from 16 bits. `to` and `from` are the same
/// length.
pub fn to_i16(from: &[f32], to: &mut [i16]) {
    assert_eq!(from.len(), to.len());
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just found.
        return unsafe { x86::to_i16(from, to) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of AArch64.
    return unsafe { arm::to_i16(from, to) };
    #[allow(unreachable_code)]
    plain::to_i16(from, to)
}

/// Float samples to 32-bit: full scale is 2^31, worked out in double
/// precision, so it is exact for audio that came from up to 24 bits.
pub fn to_i32(from: &[f32], to: &mut [i32]) {
    assert_eq!(from.len(), to.len());
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just found.
        return unsafe { x86::to_i32(from, to) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of AArch64.
    return unsafe { arm::to_i32(from, to) };
    #[allow(unreachable_code)]
    plain::to_i32(from, to)
}

/// Which instruction set the kernels use on this machine.
pub fn instruction_set() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        return "AVX2";
    }
    #[cfg(target_arch = "aarch64")]
    return "NEON";
    #[allow(unreachable_code)]
    "plain"
}

pub(crate) mod plain {
    pub fn peak(buf: &[f32]) -> f32 {
        buf.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    pub fn sample_i16(s: f32) -> i16 {
        // A value that is not a number becomes silence.
        (s * 32768.0).round_ties_even().clamp(-32768.0, 32767.0) as i16
    }

    pub fn sample_i32(s: f32) -> i32 {
        (f64::from(s) * 2_147_483_648.0).round_ties_even().clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
    }

    pub fn to_i16(from: &[f32], to: &mut [i16]) {
        for (t, f) in to.iter_mut().zip(from) {
            *t = sample_i16(*f);
        }
    }

    pub fn to_i32(from: &[f32], to: &mut [i32]) {
        for (t, f) in to.iter_mut().zip(from) {
            *t = sample_i32(*f);
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::plain;
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub unsafe fn peak(buf: &[f32]) -> f32 {
        let sign = _mm256_set1_ps(-0.0);
        let mut a = _mm256_setzero_ps();
        let mut b = _mm256_setzero_ps();
        let mut chunks = buf.chunks_exact(16);
        for c in &mut chunks {
            // With the data first, a value that is not a number leaves the
            // running maximum as it is.
            a = _mm256_max_ps(_mm256_andnot_ps(sign, _mm256_loadu_ps(c.as_ptr())), a);
            b = _mm256_max_ps(_mm256_andnot_ps(sign, _mm256_loadu_ps(c.as_ptr().add(8))), b);
        }
        let m = _mm256_max_ps(a, b);
        let m = _mm_max_ps(_mm256_castps256_ps128(m), _mm256_extractf128_ps::<1>(m));
        let m = _mm_max_ps(m, _mm_movehl_ps(m, m));
        let m = _mm_max_ss(m, _mm_shuffle_ps::<1>(m, m));
        _mm_cvtss_f32(m).max(plain::peak(chunks.remainder()))
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn to_i16(from: &[f32], to: &mut [i16]) {
        let scale = _mm256_set1_ps(32768.0);
        let (low, high) = (_mm256_set1_ps(-32768.0), _mm256_set1_ps(32767.0));
        let mut done = 0;
        while done + 16 <= from.len() {
            let convert = |at: usize| {
                let x = _mm256_loadu_ps(from.as_ptr().add(at));
                // Not a number: zero.
                let x = _mm256_and_ps(x, _mm256_cmp_ps::<_CMP_ORD_Q>(x, x));
                let x = _mm256_min_ps(_mm256_max_ps(_mm256_mul_ps(x, scale), low), high);
                // Rounds to nearest, halves to even.
                _mm256_cvtps_epi32(x)
            };
            let packed = _mm256_packs_epi32(convert(done), convert(done + 8));
            // Packing works within each half; put the halves in order.
            let packed = _mm256_permute4x64_epi64::<0b11_01_10_00>(packed);
            _mm256_storeu_si256(to.as_mut_ptr().add(done).cast(), packed);
            done += 16;
        }
        plain::to_i16(&from[done..], &mut to[done..]);
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn to_i32(from: &[f32], to: &mut [i32]) {
        let scale = _mm256_set1_pd(2_147_483_648.0);
        let (low, high) = (_mm256_set1_pd(-2_147_483_648.0), _mm256_set1_pd(2_147_483_647.0));
        let mut done = 0;
        while done + 4 <= from.len() {
            let x = _mm_loadu_ps(from.as_ptr().add(done));
            let x = _mm_and_ps(x, _mm_cmpord_ps(x, x));
            let x = _mm256_mul_pd(_mm256_cvtps_pd(x), scale);
            let x = _mm256_min_pd(_mm256_max_pd(x, low), high);
            _mm_storeu_si128(to.as_mut_ptr().add(done).cast(), _mm256_cvtpd_epi32(x));
            done += 4;
        }
        plain::to_i32(&from[done..], &mut to[done..]);
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::plain;
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn peak(buf: &[f32]) -> f32 {
        let mut a = vdupq_n_f32(0.0);
        let mut b = vdupq_n_f32(0.0);
        let mut chunks = buf.chunks_exact(8);
        for c in &mut chunks {
            // The "number" maximum passes over values that are not numbers.
            a = vmaxnmq_f32(a, vabsq_f32(vld1q_f32(c.as_ptr())));
            b = vmaxnmq_f32(b, vabsq_f32(vld1q_f32(c.as_ptr().add(4))));
        }
        vmaxnmvq_f32(vmaxnmq_f32(a, b)).max(plain::peak(chunks.remainder()))
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn to_i16(from: &[f32], to: &mut [i16]) {
        let scale = vdupq_n_f32(32768.0);
        let mut done = 0;
        while done + 8 <= from.len() {
            // Rounds to nearest, halves to even; not a number gives zero;
            // the narrowing limits to 16 bits.
            let a = vcvtnq_s32_f32(vmulq_f32(vld1q_f32(from.as_ptr().add(done)), scale));
            let b = vcvtnq_s32_f32(vmulq_f32(vld1q_f32(from.as_ptr().add(done + 4)), scale));
            vst1q_s16(to.as_mut_ptr().add(done), vcombine_s16(vqmovn_s32(a), vqmovn_s32(b)));
            done += 8;
        }
        plain::to_i16(&from[done..], &mut to[done..]);
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn to_i32(from: &[f32], to: &mut [i32]) {
        let scale = vdupq_n_f64(2_147_483_648.0);
        let mut done = 0;
        while done + 4 <= from.len() {
            let x = vld1q_f32(from.as_ptr().add(done));
            let low = vcvtnq_s64_f64(vmulq_f64(vcvt_f64_f32(vget_low_f32(x)), scale));
            let high = vcvtnq_s64_f64(vmulq_f64(vcvt_high_f64_f32(x), scale));
            vst1q_s32(to.as_mut_ptr().add(done), vcombine_s32(vqmovn_s64(low), vqmovn_s64(high)));
            done += 4;
        }
        plain::to_i32(&from[done..], &mut to[done..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spread of values: ordinary audio, exact halves, both edges of
    /// full scale and beyond, zeros of both signs, and things that are
    /// not numbers.
    fn samples(n: usize, seed: u32) -> Vec<f32> {
        let special = [
            0.0, -0.0, 1.0, -1.0, 0.999_999_94, -0.999_999_94, 1.000_000_1, -1.000_000_1, 7.5, -7.5,
            0.5 / 32768.0, 1.5 / 32768.0, 2.5 / 32768.0, -0.5 / 32768.0, -1.5 / 32768.0, -2.5 / 32768.0,
            32766.5 / 32768.0, 32767.5 / 32768.0, -32767.5 / 32768.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY,
            f32::MIN_POSITIVE, 1e-30, 3.0e38, -3.0e38,
        ];
        let mut x = seed.max(1);
        (0..n)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if x % 7 == 0 {
                    special[(x as usize / 7 + i) % special.len()]
                } else {
                    (x as f32 / u32::MAX as f32 - 0.5) * 2.2
                }
            })
            .collect()
    }

    #[test]
    fn every_form_gives_the_plain_result() {
        println!("kernels: {}", instruction_set());
        for len in [0usize, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 100, 2048, 2049] {
            for seed in 1..6 {
                let data = samples(len, seed * 77 + len as u32);
                assert_eq!(peak(&data).to_bits(), plain::peak(&data).to_bits(), "peak, {len} samples");
                let (mut a, mut b) = (vec![0i16; len], vec![0i16; len]);
                to_i16(&data, &mut a);
                plain::to_i16(&data, &mut b);
                assert_eq!(a, b, "16-bit, {len} samples");
                let (mut a, mut b) = (vec![0i32; len], vec![0i32; len]);
                to_i32(&data, &mut a);
                plain::to_i32(&data, &mut b);
                assert_eq!(a, b, "32-bit, {len} samples");
            }
        }
    }

    #[test]
    fn whole_numbers_come_back_exactly() {
        // Audio that came from 16 or 24 bits goes back to the same numbers.
        let sixteen: Vec<i16> = (-32768i32..=32767).step_by(7).map(|v| v as i16).collect();
        let floats: Vec<f32> = sixteen.iter().map(|&v| f32::from(v) / 32768.0).collect();
        let mut back = vec![0i16; floats.len()];
        to_i16(&floats, &mut back);
        assert_eq!(back, sixteen);
        let twenty_four: Vec<i32> = (-8_388_608i32..=8_388_607).step_by(1021).collect();
        let floats: Vec<f32> = twenty_four.iter().map(|&v| v as f32 / 8_388_608.0).collect();
        let mut back = vec![0i32; floats.len()];
        to_i32(&floats, &mut back);
        assert_eq!(back, twenty_four.iter().map(|v| v << 8).collect::<Vec<_>>());
        // Beyond full scale it stops at the edge.
        let mut edge = [0i16; 4];
        to_i16(&[2.0, -2.0, 1.0, -1.0], &mut edge);
        assert_eq!(edge, [32767, -32768, 32767, -32768]);
        let mut edge = [0i32; 4];
        to_i32(&[2.0, -2.0, 1.0, -1.0], &mut edge);
        assert_eq!(edge, [i32::MAX, i32::MIN, i32::MAX, i32::MIN]);
    }

    #[test]
    fn peak_passes_over_what_is_not_a_number() {
        assert_eq!(peak(&[]), 0.0);
        assert_eq!(peak(&[0.25, -0.75, f32::NAN, 0.5]), 0.75);
        let mut long = vec![0.1f32; 100];
        long[37] = f32::NAN;
        long[81] = -0.9;
        assert_eq!(peak(&long), 0.9);
        long[5] = f32::NEG_INFINITY;
        assert_eq!(peak(&long), f32::INFINITY);
    }
}
