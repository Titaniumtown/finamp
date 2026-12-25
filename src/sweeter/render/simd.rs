//! Hand-written SIMD kernels for the time stretcher: AVX2 on x86-64 (chosen
//! at run time) and NEON on AArch64, in the precision the stretcher is
//! built for.
//!
//! Every kernel is written once, over the small set of vector operations in
//! [`Ops`], and instantiated for the wide instruction set and for plain
//! scalars. The scalar instance finishes what does not fill a whole vector
//! and is the fallback elsewhere. No fused multiply-add is used and the
//! operations are applied in the same order per element, so every instance
//! gives bit-identical results.
#![allow(unsafe_op_in_unsafe_fn)]

use super::stretch::{Cx, Real};

const DOUBLE: bool = std::mem::size_of::<Real>() == 8;

/// Taylor coefficients of `atan(x) / x` in `x * x`; enough of them for the
/// range `|x| <= tan(pi / 8)` to be exact to about 1e-12 (double) or 1e-7
/// (single).
const ATAN_ALL: [f64; 14] = [
    1.0,
    -1.0 / 3.0,
    1.0 / 5.0,
    -1.0 / 7.0,
    1.0 / 9.0,
    -1.0 / 11.0,
    1.0 / 13.0,
    -1.0 / 15.0,
    1.0 / 17.0,
    -1.0 / 19.0,
    1.0 / 21.0,
    -1.0 / 23.0,
    1.0 / 25.0,
    -1.0 / 27.0,
];
const ATAN_TERMS: usize = if DOUBLE { 14 } else { 8 };

/// Taylor coefficients of `sin(x) / x` in `x * x`, for `|x| <= pi / 4`.
const SIN_ALL: [f64; 8] = [
    1.0,
    -1.0 / 6.0,
    1.0 / 120.0,
    -1.0 / 5040.0,
    1.0 / 362880.0,
    -1.0 / 39916800.0,
    1.0 / 6227020800.0,
    -1.0 / 1307674368000.0,
];
const SIN_TERMS: usize = if DOUBLE { 8 } else { 5 };

/// Taylor coefficients of `cos(x)` in `x * x`, for `|x| <= pi / 4`.
const COS_ALL: [f64; 9] = [
    1.0,
    -1.0 / 2.0,
    1.0 / 24.0,
    -1.0 / 720.0,
    1.0 / 40320.0,
    -1.0 / 3628800.0,
    1.0 / 479001600.0,
    -1.0 / 87178291200.0,
    1.0 / 20922789888000.0,
];
const COS_TERMS: usize = if DOUBLE { 9 } else { 6 };

/// pi / 2 in two parts: the value as [`Real`] holds it, and what that
/// leaves out.
const PIO2_HI: f64 = std::f64::consts::FRAC_PI_2 as Real as f64;
const PIO2_LO: f64 = std::f64::consts::FRAC_PI_2 - PIO2_HI;

/// The vector operations the kernels are built from.
pub(super) trait Ops {
    type V: Copy;
    type M: Copy;
    const LANES: usize;
    unsafe fn splat(v: f64) -> Self::V;
    unsafe fn load(p: *const Real) -> Self::V;
    unsafe fn store(p: *mut Real, v: Self::V);
    /// Loads `LANES` interleaved pairs as (firsts, seconds).
    unsafe fn load2(p: *const Real) -> (Self::V, Self::V);
    unsafe fn store2(p: *mut Real, a: Self::V, b: Self::V);
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn sub(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn mul(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn div(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn sqrt(a: Self::V) -> Self::V;
    unsafe fn abs(a: Self::V) -> Self::V;
    unsafe fn neg(a: Self::V) -> Self::V;
    unsafe fn floor(a: Self::V) -> Self::V;
    /// Nearest whole number, halves to even.
    unsafe fn round(a: Self::V) -> Self::V;
    unsafe fn lt(a: Self::V, b: Self::V) -> Self::M;
    /// `a` where the mask is set, `b` elsewhere.
    unsafe fn select(m: Self::M, a: Self::V, b: Self::V) -> Self::V;
}

pub(super) struct Scalar;

impl Ops for Scalar {
    type V = Real;
    type M = bool;
    const LANES: usize = 1;
    #[inline(always)]
    unsafe fn splat(v: f64) -> Real {
        v as Real
    }
    #[inline(always)]
    unsafe fn load(p: *const Real) -> Real {
        *p
    }
    #[inline(always)]
    unsafe fn store(p: *mut Real, v: Real) {
        *p = v
    }
    #[inline(always)]
    unsafe fn load2(p: *const Real) -> (Real, Real) {
        (*p, *p.add(1))
    }
    #[inline(always)]
    unsafe fn store2(p: *mut Real, a: Real, b: Real) {
        *p = a;
        *p.add(1) = b;
    }
    #[inline(always)]
    unsafe fn add(a: Real, b: Real) -> Real {
        a + b
    }
    #[inline(always)]
    unsafe fn sub(a: Real, b: Real) -> Real {
        a - b
    }
    #[inline(always)]
    unsafe fn mul(a: Real, b: Real) -> Real {
        a * b
    }
    #[inline(always)]
    unsafe fn div(a: Real, b: Real) -> Real {
        a / b
    }
    #[inline(always)]
    unsafe fn sqrt(a: Real) -> Real {
        a.sqrt()
    }
    #[inline(always)]
    unsafe fn abs(a: Real) -> Real {
        a.abs()
    }
    #[inline(always)]
    unsafe fn neg(a: Real) -> Real {
        -a
    }
    #[inline(always)]
    unsafe fn floor(a: Real) -> Real {
        a.floor()
    }
    #[inline(always)]
    unsafe fn round(a: Real) -> Real {
        a.round_ties_even()
    }
    #[inline(always)]
    unsafe fn lt(a: Real, b: Real) -> bool {
        a < b
    }
    #[inline(always)]
    unsafe fn select(m: bool, a: Real, b: Real) -> Real {
        if m {
            a
        } else {
            b
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) struct Avx2;

#[cfg(all(target_arch = "x86_64", not(feature = "fast-stretch")))]
impl Ops for Avx2 {
    type V = std::arch::x86_64::__m256d;
    type M = std::arch::x86_64::__m256d;
    const LANES: usize = 4;
    #[inline(always)]
    unsafe fn splat(v: f64) -> Self::V {
        std::arch::x86_64::_mm256_set1_pd(v)
    }
    #[inline(always)]
    unsafe fn load(p: *const Real) -> Self::V {
        std::arch::x86_64::_mm256_loadu_pd(p)
    }
    #[inline(always)]
    unsafe fn store(p: *mut Real, v: Self::V) {
        std::arch::x86_64::_mm256_storeu_pd(p, v)
    }
    #[inline(always)]
    unsafe fn load2(p: *const Real) -> (Self::V, Self::V) {
        use std::arch::x86_64::*;
        // a = r0 i0 r1 i1, b = r2 i2 r3 i3
        let a = _mm256_loadu_pd(p);
        let b = _mm256_loadu_pd(p.add(4));
        // unpack gives r0 r2 r1 r3; swapping the middle two puts it in order.
        (
            _mm256_permute4x64_pd::<0xD8>(_mm256_unpacklo_pd(a, b)),
            _mm256_permute4x64_pd::<0xD8>(_mm256_unpackhi_pd(a, b)),
        )
    }
    #[inline(always)]
    unsafe fn store2(p: *mut Real, a: Self::V, b: Self::V) {
        use std::arch::x86_64::*;
        let a = _mm256_permute4x64_pd::<0xD8>(a);
        let b = _mm256_permute4x64_pd::<0xD8>(b);
        _mm256_storeu_pd(p, _mm256_unpacklo_pd(a, b));
        _mm256_storeu_pd(p.add(4), _mm256_unpackhi_pd(a, b));
    }
    #[inline(always)]
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_add_pd(a, b)
    }
    #[inline(always)]
    unsafe fn sub(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_sub_pd(a, b)
    }
    #[inline(always)]
    unsafe fn mul(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_mul_pd(a, b)
    }
    #[inline(always)]
    unsafe fn div(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_div_pd(a, b)
    }
    #[inline(always)]
    unsafe fn sqrt(a: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_sqrt_pd(a)
    }
    #[inline(always)]
    unsafe fn abs(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_andnot_pd(_mm256_set1_pd(-0.0), a)
    }
    #[inline(always)]
    unsafe fn neg(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_xor_pd(_mm256_set1_pd(-0.0), a)
    }
    #[inline(always)]
    unsafe fn floor(a: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_floor_pd(a)
    }
    #[inline(always)]
    unsafe fn round(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_round_pd::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(a)
    }
    #[inline(always)]
    unsafe fn lt(a: Self::V, b: Self::V) -> Self::M {
        use std::arch::x86_64::*;
        _mm256_cmp_pd::<_CMP_LT_OQ>(a, b)
    }
    #[inline(always)]
    unsafe fn select(m: Self::M, a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_blendv_pd(b, a, m)
    }
}

#[cfg(all(target_arch = "x86_64", feature = "fast-stretch"))]
impl Ops for Avx2 {
    type V = std::arch::x86_64::__m256;
    type M = std::arch::x86_64::__m256;
    const LANES: usize = 8;
    #[inline(always)]
    unsafe fn splat(v: f64) -> Self::V {
        std::arch::x86_64::_mm256_set1_ps(v as f32)
    }
    #[inline(always)]
    unsafe fn load(p: *const Real) -> Self::V {
        std::arch::x86_64::_mm256_loadu_ps(p)
    }
    #[inline(always)]
    unsafe fn store(p: *mut Real, v: Self::V) {
        std::arch::x86_64::_mm256_storeu_ps(p, v)
    }
    #[inline(always)]
    unsafe fn load2(p: *const Real) -> (Self::V, Self::V) {
        use std::arch::x86_64::*;
        // a = r0 i0 r1 i1 | r2 i2 r3 i3, b = r4 i4 r5 i5 | r6 i6 r7 i7
        let a = _mm256_loadu_ps(p);
        let b = _mm256_loadu_ps(p.add(8));
        // The shuffle gives r0 r1 r4 r5 | r2 r3 r6 r7; swapping the middle
        // two pairs puts it in order.
        let order = |v: __m256| _mm256_castpd_ps(_mm256_permute4x64_pd::<0xD8>(_mm256_castps_pd(v)));
        (order(_mm256_shuffle_ps::<0x88>(a, b)), order(_mm256_shuffle_ps::<0xDD>(a, b)))
    }
    #[inline(always)]
    unsafe fn store2(p: *mut Real, a: Self::V, b: Self::V) {
        use std::arch::x86_64::*;
        let order = |v: __m256| _mm256_castpd_ps(_mm256_permute4x64_pd::<0xD8>(_mm256_castps_pd(v)));
        let (a, b) = (order(a), order(b));
        _mm256_storeu_ps(p, _mm256_unpacklo_ps(a, b));
        _mm256_storeu_ps(p.add(8), _mm256_unpackhi_ps(a, b));
    }
    #[inline(always)]
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_add_ps(a, b)
    }
    #[inline(always)]
    unsafe fn sub(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_sub_ps(a, b)
    }
    #[inline(always)]
    unsafe fn mul(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_mul_ps(a, b)
    }
    #[inline(always)]
    unsafe fn div(a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_div_ps(a, b)
    }
    #[inline(always)]
    unsafe fn sqrt(a: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_sqrt_ps(a)
    }
    #[inline(always)]
    unsafe fn abs(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_andnot_ps(_mm256_set1_ps(-0.0), a)
    }
    #[inline(always)]
    unsafe fn neg(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_xor_ps(_mm256_set1_ps(-0.0), a)
    }
    #[inline(always)]
    unsafe fn floor(a: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_floor_ps(a)
    }
    #[inline(always)]
    unsafe fn round(a: Self::V) -> Self::V {
        use std::arch::x86_64::*;
        _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(a)
    }
    #[inline(always)]
    unsafe fn lt(a: Self::V, b: Self::V) -> Self::M {
        use std::arch::x86_64::*;
        _mm256_cmp_ps::<_CMP_LT_OQ>(a, b)
    }
    #[inline(always)]
    unsafe fn select(m: Self::M, a: Self::V, b: Self::V) -> Self::V {
        std::arch::x86_64::_mm256_blendv_ps(b, a, m)
    }
}

#[cfg(target_arch = "aarch64")]
pub(super) struct Neon;

#[cfg(all(target_arch = "aarch64", not(feature = "fast-stretch")))]
impl Ops for Neon {
    type V = std::arch::aarch64::float64x2_t;
    type M = std::arch::aarch64::uint64x2_t;
    const LANES: usize = 2;
    #[inline(always)]
    unsafe fn splat(v: f64) -> Self::V {
        std::arch::aarch64::vdupq_n_f64(v)
    }
    #[inline(always)]
    unsafe fn load(p: *const Real) -> Self::V {
        std::arch::aarch64::vld1q_f64(p)
    }
    #[inline(always)]
    unsafe fn store(p: *mut Real, v: Self::V) {
        std::arch::aarch64::vst1q_f64(p, v)
    }
    #[inline(always)]
    unsafe fn load2(p: *const Real) -> (Self::V, Self::V) {
        let v = std::arch::aarch64::vld2q_f64(p);
        (v.0, v.1)
    }
    #[inline(always)]
    unsafe fn store2(p: *mut Real, a: Self::V, b: Self::V) {
        use std::arch::aarch64::*;
        vst2q_f64(p, float64x2x2_t(a, b))
    }
    #[inline(always)]
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vaddq_f64(a, b)
    }
    #[inline(always)]
    unsafe fn sub(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vsubq_f64(a, b)
    }
    #[inline(always)]
    unsafe fn mul(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vmulq_f64(a, b)
    }
    #[inline(always)]
    unsafe fn div(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vdivq_f64(a, b)
    }
    #[inline(always)]
    unsafe fn sqrt(a: Self::V) -> Self::V {
        std::arch::aarch64::vsqrtq_f64(a)
    }
    #[inline(always)]
    unsafe fn abs(a: Self::V) -> Self::V {
        std::arch::aarch64::vabsq_f64(a)
    }
    #[inline(always)]
    unsafe fn neg(a: Self::V) -> Self::V {
        std::arch::aarch64::vnegq_f64(a)
    }
    #[inline(always)]
    unsafe fn floor(a: Self::V) -> Self::V {
        std::arch::aarch64::vrndmq_f64(a)
    }
    #[inline(always)]
    unsafe fn round(a: Self::V) -> Self::V {
        std::arch::aarch64::vrndnq_f64(a)
    }
    #[inline(always)]
    unsafe fn lt(a: Self::V, b: Self::V) -> Self::M {
        std::arch::aarch64::vcltq_f64(a, b)
    }
    #[inline(always)]
    unsafe fn select(m: Self::M, a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vbslq_f64(m, a, b)
    }
}

#[cfg(all(target_arch = "aarch64", feature = "fast-stretch"))]
impl Ops for Neon {
    type V = std::arch::aarch64::float32x4_t;
    type M = std::arch::aarch64::uint32x4_t;
    const LANES: usize = 4;
    #[inline(always)]
    unsafe fn splat(v: f64) -> Self::V {
        std::arch::aarch64::vdupq_n_f32(v as f32)
    }
    #[inline(always)]
    unsafe fn load(p: *const Real) -> Self::V {
        std::arch::aarch64::vld1q_f32(p)
    }
    #[inline(always)]
    unsafe fn store(p: *mut Real, v: Self::V) {
        std::arch::aarch64::vst1q_f32(p, v)
    }
    #[inline(always)]
    unsafe fn load2(p: *const Real) -> (Self::V, Self::V) {
        let v = std::arch::aarch64::vld2q_f32(p);
        (v.0, v.1)
    }
    #[inline(always)]
    unsafe fn store2(p: *mut Real, a: Self::V, b: Self::V) {
        use std::arch::aarch64::*;
        vst2q_f32(p, float32x4x2_t(a, b))
    }
    #[inline(always)]
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vaddq_f32(a, b)
    }
    #[inline(always)]
    unsafe fn sub(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vsubq_f32(a, b)
    }
    #[inline(always)]
    unsafe fn mul(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vmulq_f32(a, b)
    }
    #[inline(always)]
    unsafe fn div(a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vdivq_f32(a, b)
    }
    #[inline(always)]
    unsafe fn sqrt(a: Self::V) -> Self::V {
        std::arch::aarch64::vsqrtq_f32(a)
    }
    #[inline(always)]
    unsafe fn abs(a: Self::V) -> Self::V {
        std::arch::aarch64::vabsq_f32(a)
    }
    #[inline(always)]
    unsafe fn neg(a: Self::V) -> Self::V {
        std::arch::aarch64::vnegq_f32(a)
    }
    #[inline(always)]
    unsafe fn floor(a: Self::V) -> Self::V {
        std::arch::aarch64::vrndmq_f32(a)
    }
    #[inline(always)]
    unsafe fn round(a: Self::V) -> Self::V {
        std::arch::aarch64::vrndnq_f32(a)
    }
    #[inline(always)]
    unsafe fn lt(a: Self::V, b: Self::V) -> Self::M {
        std::arch::aarch64::vcltq_f32(a, b)
    }
    #[inline(always)]
    unsafe fn select(m: Self::M, a: Self::V, b: Self::V) -> Self::V {
        std::arch::aarch64::vbslq_f32(m, a, b)
    }
}

// ---------------------------------------------------------------------------
// Maths shared by the kernels.

/// `c[0] + c[1] z + c[2] z^2 + ...`
#[inline(always)]
unsafe fn horner<O: Ops>(c: &[f64], z: O::V) -> O::V {
    let mut acc = O::splat(c[c.len() - 1]);
    for k in (0..c.len() - 1).rev() {
        acc = O::add(O::mul(acc, z), O::splat(c[k]));
    }
    acc
}

/// The angle of `(x, y)`, in `[-pi, pi]`; zero for the origin.
#[inline(always)]
unsafe fn atan2<O: Ops>(y: O::V, x: O::V) -> O::V {
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, PI};
    let zero = O::splat(0.0);
    let one = O::splat(1.0);
    let (ax, ay) = (O::abs(x), O::abs(y));
    // The smaller over the larger keeps the ratio within 0..=1.
    let steep = O::lt(ax, ay);
    let large = O::select(steep, ay, ax);
    let small = O::select(steep, ax, ay);
    let t = O::select(O::lt(zero, large), O::div(small, large), zero);
    // Above tan(pi/8), work from pi/4 instead: atan t = pi/4 + atan((t-1)/(t+1)).
    let upper = O::lt(O::splat(0.414_213_562_373_095_03), t);
    let r = O::select(upper, O::div(O::sub(t, one), O::add(t, one)), t);
    let a = O::mul(r, horner::<O>(&ATAN_ALL[..ATAN_TERMS], O::mul(r, r)));
    let a = O::select(upper, O::add(a, O::splat(FRAC_PI_4)), a);
    let a = O::select(steep, O::sub(O::splat(FRAC_PI_2), a), a);
    let a = O::select(O::lt(x, zero), O::sub(O::splat(PI), a), a);
    O::select(O::lt(y, zero), O::neg(a), a)
}

/// `(sin x, cos x)` for moderate `x` (a few turns either way).
#[inline(always)]
unsafe fn sin_cos<O: Ops>(x: O::V) -> (O::V, O::V) {
    // Quarter turns to take off, leaving |r| <= pi/4.
    let q = O::round(O::mul(x, O::splat(std::f64::consts::FRAC_2_PI)));
    let r = O::sub(O::sub(x, O::mul(q, O::splat(PIO2_HI))), O::mul(q, O::splat(PIO2_LO)));
    let z = O::mul(r, r);
    let sin = O::mul(r, horner::<O>(&SIN_ALL[..SIN_TERMS], z));
    let cos = horner::<O>(&COS_ALL[..COS_TERMS], z);
    // Which quarter: q modulo 4, then its low bit.
    let m = O::sub(q, O::mul(O::splat(4.0), O::floor(O::mul(q, O::splat(0.25)))));
    let low = O::sub(m, O::mul(O::splat(2.0), O::floor(O::mul(m, O::splat(0.5)))));
    let odd = O::lt(O::splat(0.5), low);
    let s = O::select(odd, cos, sin);
    let c = O::select(odd, sin, cos);
    // Quarters 2 and 3 negate the sine, 1 and 2 the cosine.
    let s = O::select(O::lt(O::splat(1.5), m), O::neg(s), s);
    let c = O::select(O::lt(O::splat(0.5), m), O::select(O::lt(O::splat(2.5), m), c, O::neg(c)), c);
    (s, c)
}

// ---------------------------------------------------------------------------
// Kernel bodies. Each works on elements `from..to`, `O::LANES` at a time;
// `to - from` must be a multiple of `O::LANES`.

#[inline(always)]
unsafe fn mul_body<O: Ops>(dst: *mut Real, a: *const Real, b: *const Real, from: usize, to: usize) {
    let mut i = from;
    while i < to {
        O::store(dst.add(i), O::mul(O::load(a.add(i)), O::load(b.add(i))));
        i += O::LANES;
    }
}

#[inline(always)]
unsafe fn mag_body<O: Ops>(mag: *mut Real, spec: *const Real, from: usize, to: usize) {
    let mut i = from;
    while i < to {
        let (re, im) = O::load2(spec.add(2 * i));
        O::store(mag.add(i), O::sqrt(O::add(O::mul(re, re), O::mul(im, im))));
        i += O::LANES;
    }
}

/// `dst += x * scale * w`
#[inline(always)]
unsafe fn ola_body<O: Ops>(dst: *mut Real, x: *const Real, w: *const Real, scale: Real, from: usize, to: usize) {
    let scale = O::splat(scale as f64);
    let mut i = from;
    while i < to {
        let v = O::mul(O::mul(O::load(x.add(i)), scale), O::load(w.add(i)));
        O::store(dst.add(i), O::add(O::load(dst.add(i)), v));
        i += O::LANES;
    }
}

/// `dst += w * w`
#[inline(always)]
unsafe fn square_body<O: Ops>(dst: *mut Real, w: *const Real, from: usize, to: usize) {
    let mut i = from;
    while i < to {
        let v = O::load(w.add(i));
        O::store(dst.add(i), O::add(O::load(dst.add(i)), O::mul(v, v)));
        i += O::LANES;
    }
}

/// Pointers for [`coherence`]: output, input spectrum, rotation and
/// magnitude of the left channel, then of the right.
#[derive(Clone, Copy)]
pub(super) struct Stereo {
    out: [*mut Real; 2],
    spec: [*const Real; 2],
    rot: [*const Real; 2],
    mag: [*const Real; 2],
}

#[inline(always)]
unsafe fn coherence_body<O: Ops>(s: Stereo, from: usize, to: usize) {
    let zero = O::splat(0.0);
    let floor = O::splat(1e-24);
    let mut i = from;
    while i < to {
        let (sl_re, sl_im) = O::load2(s.spec[0].add(2 * i));
        let (sr_re, sr_im) = O::load2(s.spec[1].add(2 * i));
        let (rl_re, rl_im) = O::load2(s.rot[0].add(2 * i));
        let (rr_re, rr_im) = O::load2(s.rot[1].add(2 * i));
        let ml = O::load(s.mag[0].add(i));
        let mr = O::load(s.mag[1].add(i));
        // The magnitude-weighted mean rotation of the two channels.
        let sum_re = O::add(O::add(zero, O::mul(rl_re, ml)), O::mul(rr_re, mr));
        let sum_im = O::add(O::add(zero, O::mul(rl_im, ml)), O::mul(rr_im, mr));
        let norm_sq = O::add(O::mul(sum_re, sum_re), O::mul(sum_im, sum_im));
        let norm = O::sqrt(norm_sq);
        // Too small to have a direction: each channel keeps its own.
        let own = O::lt(norm_sq, floor);
        let l_re = O::select(own, rl_re, O::div(sum_re, norm));
        let l_im = O::select(own, rl_im, O::div(sum_im, norm));
        let r_re = O::select(own, rr_re, O::div(sum_re, norm));
        let r_im = O::select(own, rr_im, O::div(sum_im, norm));
        O::store2(
            s.out[0].add(2 * i),
            O::sub(O::mul(sl_re, l_re), O::mul(sl_im, l_im)),
            O::add(O::mul(sl_re, l_im), O::mul(sl_im, l_re)),
        );
        O::store2(
            s.out[1].add(2 * i),
            O::sub(O::mul(sr_re, r_re), O::mul(sr_im, r_im)),
            O::add(O::mul(sr_re, r_im), O::mul(sr_im, r_re)),
        );
        i += O::LANES;
    }
}

/// The inputs of [`advance`], one array per component, and its output.
pub(super) struct Advance {
    /// This frame's input spectrum at each bin.
    pub spec: [Vec<Real>; 2],
    /// The previous frame's input and output spectra.
    pub prev_in: [Vec<Real>; 2],
    pub prev_out: [Vec<Real>; 2],
    /// One analysis hop of the bin's centre frequency, as a unit vector.
    pub centre: [Vec<Real>; 2],
    /// One synthesis hop of the bin's centre frequency, as a unit vector.
    pub carry: [Vec<Real>; 2],
    /// The rotation each bin gets (output phase minus input phase).
    pub rot: [Vec<Real>; 2],
}

impl Advance {
    pub fn new(room: usize) -> Self {
        let pair = || [Vec::with_capacity(room), Vec::with_capacity(room)];
        Self { spec: pair(), prev_in: pair(), prev_out: pair(), centre: pair(), carry: pair(), rot: pair() }
    }

    pub fn clear(&mut self) {
        for group in [&mut self.spec, &mut self.prev_in, &mut self.prev_out, &mut self.centre, &mut self.carry] {
            for v in group.iter_mut() {
                v.clear();
            }
        }
    }

    pub fn len(&self) -> usize {
        self.spec[0].len()
    }

    pub fn push(&mut self, spec: Cx, prev_in: Cx, prev_out: Cx, centre: Cx, carry: Cx) {
        for (group, z) in [
            (&mut self.spec, spec),
            (&mut self.prev_in, prev_in),
            (&mut self.prev_out, prev_out),
            (&mut self.centre, centre),
            (&mut self.carry, carry),
        ] {
            group[0].push(z.re);
            group[1].push(z.im);
        }
    }
}

#[derive(Clone, Copy)]
struct AdvancePtrs {
    spec: [*const Real; 2],
    prev_in: [*const Real; 2],
    prev_out: [*const Real; 2],
    centre: [*const Real; 2],
    carry: [*const Real; 2],
    rot: [*mut Real; 2],
}

/// `z / |z|`, or 1 for zero.
#[inline(always)]
unsafe fn unit<O: Ops>(re: O::V, im: O::V) -> (O::V, O::V) {
    let zero = O::splat(0.0);
    let norm_sq = O::add(O::mul(re, re), O::mul(im, im));
    let norm = O::sqrt(norm_sq);
    let some = O::lt(zero, norm_sq);
    (O::select(some, O::div(re, norm), O::splat(1.0)), O::select(some, O::div(im, norm), zero))
}

#[inline(always)]
unsafe fn advance_body<O: Ops>(p: AdvancePtrs, ratio: Real, from: usize, to: usize) {
    let ratio = O::splat(ratio as f64);
    let mut i = from;
    while i < to {
        let (sp_re, sp_im) = (O::load(p.spec[0].add(i)), O::load(p.spec[1].add(i)));
        let (pi_re, pi_im) = (O::load(p.prev_in[0].add(i)), O::load(p.prev_in[1].add(i)));
        let (po_re, po_im) = (O::load(p.prev_out[0].add(i)), O::load(p.prev_out[1].add(i)));
        let (ce_re, ce_im) = (O::load(p.centre[0].add(i)), O::load(p.centre[1].add(i)));
        let (ca_re, ca_im) = (O::load(p.carry[0].add(i)), O::load(p.carry[1].add(i)));
        // How far the bin's phase moved since the last frame...
        let st_re = O::add(O::mul(sp_re, pi_re), O::mul(sp_im, pi_im));
        let st_im = O::sub(O::mul(sp_im, pi_re), O::mul(sp_re, pi_im));
        // ...beyond what its centre frequency accounts for.
        let d_re = O::add(O::mul(st_re, ce_re), O::mul(st_im, ce_im));
        let d_im = O::sub(O::mul(st_im, ce_re), O::mul(st_re, ce_im));
        let delta = atan2::<O>(d_im, d_re);
        // Scaled to the synthesis hop, on top of the centre frequency's share.
        let (sin, cos) = sin_cos::<O>(O::mul(delta, ratio));
        let e_re = O::sub(O::mul(cos, ca_re), O::mul(sin, ca_im));
        let e_im = O::add(O::mul(cos, ca_im), O::mul(sin, ca_re));
        // The previous output phase minus this frame's input phase.
        let (uo_re, uo_im) = unit::<O>(po_re, po_im);
        let (us_re, us_im) = unit::<O>(sp_re, sp_im);
        let u_re = O::add(O::mul(uo_re, us_re), O::mul(uo_im, us_im));
        let u_im = O::sub(O::mul(uo_im, us_re), O::mul(uo_re, us_im));
        O::store(p.rot[0].add(i), O::sub(O::mul(u_re, e_re), O::mul(u_im, e_im)));
        O::store(p.rot[1].add(i), O::add(O::mul(u_re, e_im), O::mul(u_im, e_re)));
        i += O::LANES;
    }
}

// ---------------------------------------------------------------------------
// Dispatch.

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::*;

    #[target_feature(enable = "avx2")]
    pub unsafe fn mul_body(dst: *mut Real, a: *const Real, b: *const Real, from: usize, to: usize) {
        super::mul_body::<Avx2>(dst, a, b, from, to)
    }
    #[target_feature(enable = "avx2")]
    pub unsafe fn mag_body(mag: *mut Real, spec: *const Real, from: usize, to: usize) {
        super::mag_body::<Avx2>(mag, spec, from, to)
    }
    #[target_feature(enable = "avx2")]
    pub unsafe fn ola_body(dst: *mut Real, x: *const Real, w: *const Real, scale: Real, from: usize, to: usize) {
        super::ola_body::<Avx2>(dst, x, w, scale, from, to)
    }
    #[target_feature(enable = "avx2")]
    pub unsafe fn square_body(dst: *mut Real, w: *const Real, from: usize, to: usize) {
        super::square_body::<Avx2>(dst, w, from, to)
    }
    #[target_feature(enable = "avx2")]
    pub unsafe fn coherence_body(s: Stereo, from: usize, to: usize) {
        super::coherence_body::<Avx2>(s, from, to)
    }
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn advance_body(p: AdvancePtrs, ratio: Real, from: usize, to: usize) {
        super::advance_body::<Avx2>(p, ratio, from, to)
    }
}

/// Which instruction set the kernels use on this machine.
pub fn instruction_set() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    if wide() {
        return "AVX2";
    }
    #[cfg(target_arch = "aarch64")]
    if wide() {
        return "NEON";
    }
    "scalar"
}

/// Whether the wide instruction set may be used. `RUSTYAMP_NO_SIMD` in the
/// environment turns it off, for comparing against the scalar path.
#[allow(unreachable_code)]
#[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64")), allow(dead_code))]
fn wide() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ALLOWED.get_or_init(|| std::env::var_os("RUSTYAMP_NO_SIMD").is_none()) {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    return std::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "aarch64")]
    return true;
    false
}

/// Runs a kernel body over `0..n`: whole vectors with the wide instruction
/// set, the rest with scalars.
macro_rules! run {
    ($body:ident, $n:expr $(, $arg:expr)*) => {{
        let n: usize = $n;
        #[allow(unused_mut)]
        let mut done = 0usize;
        #[cfg(target_arch = "x86_64")]
        if wide() {
            let end = n - n % <Avx2 as Ops>::LANES;
            // Safety: AVX2 was detected, and the callers checked the lengths.
            unsafe { avx2::$body($($arg,)* 0, end) };
            done = end;
        }
        #[cfg(target_arch = "aarch64")]
        if wide() {
            let end = n - n % <Neon as Ops>::LANES;
            // Safety: NEON is part of AArch64; the callers checked the lengths.
            unsafe { $body::<Neon>($($arg,)* 0, end) };
            done = end;
        }
        // Safety: the callers checked the lengths.
        unsafe { $body::<Scalar>($($arg,)* done, n) };
    }};
}

/// `dst[i] = a[i] * b[i]`
pub(super) fn multiply(dst: &mut [Real], a: &[Real], b: &[Real]) {
    assert!(a.len() == dst.len() && b.len() == dst.len());
    run!(mul_body, dst.len(), dst.as_mut_ptr(), a.as_ptr(), b.as_ptr());
}

/// `mag[i] = |spec[i]|`
pub(super) fn magnitudes(mag: &mut [Real], spec: &[Cx]) {
    assert!(spec.len() == mag.len());
    run!(mag_body, mag.len(), mag.as_mut_ptr(), spec.as_ptr() as *const Real);
}

/// `dst[i] += x[i] * scale * w[i]`
pub(super) fn overlap_add(dst: &mut [Real], x: &[Real], w: &[Real], scale: Real) {
    assert!(x.len() == dst.len() && w.len() == dst.len());
    run!(ola_body, dst.len(), dst.as_mut_ptr(), x.as_ptr(), w.as_ptr(), scale);
}

/// `dst[i] += w[i] * w[i]`
pub(super) fn add_squares(dst: &mut [Real], w: &[Real]) {
    assert!(w.len() == dst.len());
    run!(square_body, dst.len(), dst.as_mut_ptr(), w.as_ptr());
}

/// Gives both channels of every bin the same rotation, the mean of the two
/// weighted by magnitude, and writes the rotated spectra to `out`. Where
/// the mean has no direction each channel keeps its own rotation.
pub(super) fn coherence(out: [&mut [Cx]; 2], spec: [&[Cx]; 2], rot: [&[Cx]; 2], mag: [&[Real]; 2]) {
    let n = out[0].len();
    assert!(out[1].len() == n);
    assert!(spec.iter().chain(&rot).all(|s| s.len() == n) && mag.iter().all(|m| m.len() == n));
    let [out_l, out_r] = out;
    let s = Stereo {
        out: [out_l.as_mut_ptr() as *mut Real, out_r.as_mut_ptr() as *mut Real],
        spec: [spec[0].as_ptr() as *const Real, spec[1].as_ptr() as *const Real],
        rot: [rot[0].as_ptr() as *const Real, rot[1].as_ptr() as *const Real],
        mag: [mag[0].as_ptr(), mag[1].as_ptr()],
    };
    run!(coherence_body, n, s);
}

/// Works out the rotation of every bin gathered in `a`: its previous output
/// phase carried on by its measured phase advance scaled by `ratio` (the
/// synthesis hop over the analysis hop).
pub(super) fn advance(a: &mut Advance, ratio: Real) {
    let n = a.len();
    for v in a.rot.iter_mut() {
        v.resize(n, 0.0);
    }
    let all = [&a.spec, &a.prev_in, &a.prev_out, &a.centre, &a.carry];
    assert!(all.iter().all(|g| g[0].len() == n && g[1].len() == n));
    let ptr = |g: &[Vec<Real>; 2]| [g[0].as_ptr(), g[1].as_ptr()];
    let p = AdvancePtrs {
        spec: ptr(&a.spec),
        prev_in: ptr(&a.prev_in),
        prev_out: ptr(&a.prev_out),
        centre: ptr(&a.centre),
        carry: ptr(&a.carry),
        rot: [a.rot[0].as_mut_ptr(), a.rot[1].as_mut_ptr()],
    };
    run!(advance_body, n, p, ratio);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(n: usize, seed: u64, span: f64) -> Vec<Real> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0) as Real * span as Real
            })
            .collect()
    }

    fn pairs(v: &[Real]) -> Vec<Cx> {
        v.chunks_exact(2).map(|c| Cx::new(c[0], c[1])).collect()
    }

    fn tolerance() -> f64 {
        if DOUBLE {
            2e-11
        } else {
            2e-6
        }
    }

    #[test]
    fn angles_match_the_library() {
        let xs = random(4000, 1, 3.0);
        let ys = random(4000, 2, 3.0);
        let mut worst = 0.0f64;
        for (&y, &x) in ys.iter().zip(&xs) {
            let got = unsafe { atan2::<Scalar>(y, x) } as f64;
            worst = worst.max((got - (y as f64).atan2(x as f64)).abs());
        }
        // The axes and the origin.
        for (y, x, want) in [(0.0, 1.0, 0.0), (1.0, 0.0, 1.5707963267948966), (0.0, -1.0, 3.141592653589793), (-1.0, 0.0, -1.5707963267948966), (0.0, 0.0, 0.0)] {
            let got = unsafe { atan2::<Scalar>(y as Real, x as Real) } as f64;
            worst = worst.max((got - want).abs());
        }
        assert!(worst < tolerance(), "atan2 off by {worst:e}");
    }

    #[test]
    fn sines_match_the_library() {
        let mut worst = 0.0f64;
        for &x in &random(4000, 3, 20.0) {
            let (s, c) = unsafe { sin_cos::<Scalar>(x) };
            worst = worst.max((s as f64 - (x as f64).sin()).abs()).max((c as f64 - (x as f64).cos()).abs());
        }
        // Several turns away costs single precision a little more.
        assert!(worst < tolerance() * 4.0, "sin/cos off by {worst:e}");
    }

    /// Runs `f` with the wide path and again with scalars only.
    fn both<T: PartialEq + std::fmt::Debug>(f: impl Fn(bool) -> T) {
        assert_eq!(f(true), f(false));
    }

    fn bits(v: &[Real]) -> Vec<u64> {
        v.iter().map(|x| x.to_bits() as u64).collect()
    }

    // Lengths chosen to leave every possible remainder.
    const LENGTHS: [usize; 6] = [0, 1, 7, 64, 131, 1026];

    /// Calls a body with the wide instruction set where there is one.
    macro_rules! direct {
        ($wide:expr, $body:ident, $n:expr $(, $arg:expr)*) => {{
            let n: usize = $n;
            #[allow(unused_mut)]
            let mut done = 0usize;
            #[cfg(target_arch = "x86_64")]
            if $wide && std::is_x86_feature_detected!("avx2") {
                let end = n - n % <Avx2 as Ops>::LANES;
                unsafe { avx2::$body($($arg,)* 0, end) };
                done = end;
            }
            #[cfg(target_arch = "aarch64")]
            if $wide {
                let end = n - n % <Neon as Ops>::LANES;
                unsafe { $body::<Neon>($($arg,)* 0, end) };
                done = end;
            }
            unsafe { $body::<Scalar>($($arg,)* done, n) };
        }};
    }

    #[test]
    fn wide_and_scalar_agree_bit_for_bit() {
        for n in LENGTHS {
            let a = random(n, 10, 2.0);
            let b = random(n, 11, 2.0);
            let c = random(2 * n, 12, 2.0);
            both(|wide| {
                let mut dst = vec![0.0 as Real; n];
                direct!(wide, mul_body, n, dst.as_mut_ptr(), a.as_ptr(), b.as_ptr());
                bits(&dst)
            });
            both(|wide| {
                let mut dst = vec![0.0 as Real; n];
                direct!(wide, mag_body, n, dst.as_mut_ptr(), c.as_ptr());
                bits(&dst)
            });
            both(|wide| {
                let mut dst = random(n, 13, 1.0);
                direct!(wide, ola_body, n, dst.as_mut_ptr(), a.as_ptr(), b.as_ptr(), 0.37 as Real);
                direct!(wide, square_body, n, dst.as_mut_ptr(), a.as_ptr());
                bits(&dst)
            });
            both(|wide| {
                let (sl, sr) = (random(2 * n, 20, 2.0), random(2 * n, 21, 2.0));
                let (rl, rr) = (random(2 * n, 22, 1.0), random(2 * n, 23, 1.0));
                // Some bins with nothing in them, to take the other branch.
                let mut ml = random(n, 24, 1.0);
                let mut mr = random(n, 25, 1.0);
                for k in (0..n).step_by(5) {
                    ml[k] = 0.0;
                    mr[k] = 0.0;
                }
                let (mut ol, mut or) = (vec![0.0 as Real; 2 * n], vec![0.0 as Real; 2 * n]);
                let s = Stereo {
                    out: [ol.as_mut_ptr(), or.as_mut_ptr()],
                    spec: [sl.as_ptr(), sr.as_ptr()],
                    rot: [rl.as_ptr(), rr.as_ptr()],
                    mag: [ml.as_ptr(), mr.as_ptr()],
                };
                direct!(wide, coherence_body, n, s);
                (bits(&ol), bits(&or))
            });
            both(|wide| {
                let mut a = Advance::new(n);
                let v: Vec<Vec<Cx>> = (0..5).map(|k| pairs(&random(2 * n, 30 + k, 2.0))).collect();
                for i in 0..n {
                    // Every seventh bin has no previous output.
                    let prev_out = if i % 7 == 0 { Cx::new(0.0, 0.0) } else { v[2][i] };
                    a.push(v[0][i], v[1][i], prev_out, v[3][i], v[4][i]);
                }
                for r in a.rot.iter_mut() {
                    r.resize(n, 0.0);
                }
                let ptr = |g: &[Vec<Real>; 2]| [g[0].as_ptr(), g[1].as_ptr()];
                let p = AdvancePtrs {
                    spec: ptr(&a.spec),
                    prev_in: ptr(&a.prev_in),
                    prev_out: ptr(&a.prev_out),
                    centre: ptr(&a.centre),
                    carry: ptr(&a.carry),
                    rot: [a.rot[0].as_mut_ptr(), a.rot[1].as_mut_ptr()],
                };
                direct!(wide, advance_body, n, p, 1.19 as Real);
                (bits(&a.rot[0]), bits(&a.rot[1]))
            });
        }
    }

    #[test]
    fn advance_matches_the_plain_formula() {
        // One bin, worked out the long way in double precision.
        let n = 64usize;
        let v: Vec<Vec<Cx>> = (0..3).map(|k| pairs(&random(2 * n, 40 + k, 2.0))).collect();
        let ratio = 1.23f64;
        let mut a = Advance::new(n);
        let turn = |x: f64| Cx::new(x.cos() as Real, x.sin() as Real);
        let omega: Vec<f64> = (0..n).map(|j| 0.3 * j as f64).collect();
        for i in 0..n {
            a.push(v[0][i], v[1][i], v[2][i], turn(omega[i]), turn(omega[i] * ratio));
        }
        advance(&mut a, ratio as Real);
        let mut worst = 0.0f64;
        for i in 0..n {
            let arg = |z: Cx| (z.im as f64).atan2(z.re as f64);
            let mut delta = arg(v[0][i]) - arg(v[1][i]) - omega[i];
            delta -= 2.0 * std::f64::consts::PI * ((delta + std::f64::consts::PI) / (2.0 * std::f64::consts::PI)).floor();
            let want = arg(v[2][i]) - arg(v[0][i]) + (delta + omega[i]) * ratio;
            let got = (a.rot[1][i] as f64).atan2(a.rot[0][i] as f64);
            let diff = (want - got).rem_euclid(2.0 * std::f64::consts::PI);
            worst = worst.max(diff.min(2.0 * std::f64::consts::PI - diff));
            let size = (a.rot[0][i] as f64).hypot(a.rot[1][i] as f64);
            worst = worst.max((size - 1.0).abs());
        }
        assert!(worst < tolerance() * 50.0, "rotation off by {worst:e}");
    }
}
