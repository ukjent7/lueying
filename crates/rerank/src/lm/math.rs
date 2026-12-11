//! 数值内核:点积、分块线性、层归一化、QKV 拆分与激活函数。
//!
//! 与权重精度有关的分支都收在这里;上层只调 [`Matrix`] 的行点积与
//! `linear_into` 等入口。块化内核的求和顺序与标量参考一致,由测试逐位钉住。

use crate::lm::weights::Tensor;
use rayon::prelude::*;

/// 把内核编成基线与 AVX2 两份,运行时按 CPU 挑一份。
///
/// 发布目标是 x86-64 基线,只有 SSE2,而老机型的低端型号没有 AVX2,不能整包抬高目标。
/// 这里只开 AVX2、不开 FMA:编译器不会改浮点运算顺序,两份结果逐位相同,
/// 区别只是向量宽一倍,`i8` 也能一条指令扩宽。其他架构只有基线一份。
macro_rules! dispatched {
    (
        $(#[$attr:meta])*
        fn $name:ident $(<const $generic:ident: usize>)? = $kernel:ident
        ($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;
    ) => {
        $(#[$attr])*
        #[allow(unsafe_code)]
        pub(crate) fn $name $(<const $generic: usize>)? ($($arg: $ty),*) $(-> $ret)? {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn avx2 $(<const $generic: usize>)? ($($arg: $ty),*) $(-> $ret)? {
                    $kernel $(::<$generic>)? ($($arg),*)
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: 上一行已确认当前 CPU 支持 AVX2。
                    return unsafe { avx2 $(::<$generic>)? ($($arg),*) };
                }
            }
            $kernel $(::<$generic>)? ($($arg),*)
        }
    };
}

/// A weight matrix, kept in whatever precision the file stored it in.
///
/// Quantized matrices are not expanded on load. A per-output-row scale is a constant factor for the
/// whole row, so it lifts out of the dot product and multiplies the result once — identical
/// arithmetic, a quarter of the memory. The model runs inside an iOS keyboard extension, where
/// turning a 4.5 MB file into 24.5 MB resident is most of what the process is allowed.
pub(crate) struct Matrix {
    pub(crate) inner: Tensor,
}

fn dequant4_sym_kernel(
    packed: &[u8],
    scales: &[f32],
    scale_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    let groups = out.len() / group_size;
    let bytes_per_group = group_size / 2;
    for g in 0..groups {
        let scale = scales[scale_base + g];
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let target = &mut out[g * group_size..(g + 1) * group_size];
        for (i, &byte) in input.iter().enumerate() {
            // Shifting the nibble into the high half of an i8 and arithmetic-shifting back
            // sign-extends the 4-bit two's-complement value without a branch.
            let lo = ((byte & 0x0f) as i8).wrapping_shl(4) >> 4;
            let hi = ((byte >> 4) as i8).wrapping_shl(4) >> 4;
            target[i * 2] = f32::from(lo) * scale;
            target[i * 2 + 1] = f32::from(hi) * scale;
        }
    }
}

fn dequant4_asym_kernel(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    let groups = out.len() / group_size;
    let bytes_per_group = group_size / 2;
    for g in 0..groups {
        let scale = scales[meta_base + g];
        let zero = zeros[meta_base + g];
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let target = &mut out[g * group_size..(g + 1) * group_size];
        for (i, &byte) in input.iter().enumerate() {
            target[i * 2] = (f32::from(byte & 0x0f) - zero) * scale;
            target[i * 2 + 1] = (f32::from(byte >> 4) - zero) * scale;
        }
    }
}

/// Explicit AVX2 nibble decode: 16 packed bytes -> 32 interleaved signed int8 values,
/// position-ordered (lo of byte i at 2i, hi at 2i+1), using a single pshufb LUT.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn decode16_nibbles_sym(
    input: std::arch::x86_64::__m128i,
) -> (std::arch::x86_64::__m128i, std::arch::x86_64::__m128i) {
    use std::arch::x86_64::*;
    let lo = _mm_and_si128(input, _mm_set1_epi8(0x0f));
    let hi = _mm_and_si128(_mm_srli_epi16(input, 4), _mm_set1_epi8(0x0f));
    // Two's-complement nibble lookup: index n holds signed value of nibble n.
    let lut = _mm_setr_epi8(0, 1, 2, 3, 4, 5, 6, 7, -8, -7, -6, -5, -4, -3, -2, -1);
    let lo_s = _mm_shuffle_epi8(lut, lo);
    let hi_s = _mm_shuffle_epi8(lut, hi);
    // Interleave: positions 2i <- lo_i, 2i+1 <- hi_i. unpacklo covers bytes 0..7, unpackhi 8..15.
    (_mm_unpacklo_epi8(lo_s, hi_s), _mm_unpackhi_epi8(lo_s, hi_s))
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn decode16_nibbles_asym(
    input: std::arch::x86_64::__m128i,
) -> (std::arch::x86_64::__m128i, std::arch::x86_64::__m128i) {
    use std::arch::x86_64::*;
    let lo = _mm_and_si128(input, _mm_set1_epi8(0x0f));
    let hi = _mm_and_si128(_mm_srli_epi16(input, 4), _mm_set1_epi8(0x0f));
    (_mm_unpacklo_epi8(lo, hi), _mm_unpackhi_epi8(lo, hi))
}

/// Widen 8 int8 lanes (low half of an xmm) to f32x8, exactly `f32::from` per lane.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn widen8_i8_f32(x: std::arch::x86_64::__m128i) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::*;
    _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(x))
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn dequant4_sym_avx2(
    packed: &[u8],
    scales: &[f32],
    scale_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    use std::arch::x86_64::*;
    let groups = out.len() / group_size;
    let bytes_per_group = group_size / 2;
    for g in 0..groups {
        let scale = scales[scale_base + g];
        let vscale = _mm256_set1_ps(scale);
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let target = &mut out[g * group_size..(g + 1) * group_size];
        let mut byte_at = 0usize;
        // 16 bytes -> 32 weights per step.
        while byte_at + 16 <= bytes_per_group {
            let raw = _mm_loadu_si128(input.as_ptr().add(byte_at) as *const __m128i);
            let (first, second) = decode16_nibbles_sym(raw);
            let out_base = byte_at * 2;
            for (half, lane_off) in [(first, 0usize), (second, 16usize)] {
                let lo8 = widen8_i8_f32(half);
                let hi8 = widen8_i8_f32(_mm_srli_si128(half, 8));
                _mm256_storeu_ps(
                    target.as_mut_ptr().add(out_base + lane_off),
                    _mm256_mul_ps(lo8, vscale),
                );
                _mm256_storeu_ps(
                    target.as_mut_ptr().add(out_base + lane_off + 8),
                    _mm256_mul_ps(hi8, vscale),
                );
            }
            byte_at += 16;
        }
        for (i, &byte) in input[byte_at..].iter().enumerate() {
            let i = byte_at + i;
            let lo = ((byte & 0x0f) as i8).wrapping_shl(4) >> 4;
            let hi = ((byte >> 4) as i8).wrapping_shl(4) >> 4;
            target[i * 2] = f32::from(lo) * scale;
            target[i * 2 + 1] = f32::from(hi) * scale;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn dequant4_asym_avx2(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    use std::arch::x86_64::*;
    let groups = out.len() / group_size;
    let bytes_per_group = group_size / 2;
    for g in 0..groups {
        let scale = scales[meta_base + g];
        let zero = zeros[meta_base + g];
        let vscale = _mm256_set1_ps(scale);
        let vzero = _mm256_set1_ps(zero);
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let target = &mut out[g * group_size..(g + 1) * group_size];
        let mut byte_at = 0usize;
        while byte_at + 16 <= bytes_per_group {
            let raw = _mm_loadu_si128(input.as_ptr().add(byte_at) as *const __m128i);
            let (first, second) = decode16_nibbles_asym(raw);
            let out_base = byte_at * 2;
            for (half, lane_off) in [(first, 0usize), (second, 16usize)] {
                let lo8 = widen8_i8_f32(half);
                let hi8 = widen8_i8_f32(_mm_srli_si128(half, 8));
                _mm256_storeu_ps(
                    target.as_mut_ptr().add(out_base + lane_off),
                    _mm256_mul_ps(_mm256_sub_ps(lo8, vzero), vscale),
                );
                _mm256_storeu_ps(
                    target.as_mut_ptr().add(out_base + lane_off + 8),
                    _mm256_mul_ps(_mm256_sub_ps(hi8, vzero), vscale),
                );
            }
            byte_at += 16;
        }
        for (i, &byte) in input[byte_at..].iter().enumerate() {
            let i = byte_at + i;
            target[i * 2] = (f32::from(byte & 0x0f) - zero) * scale;
            target[i * 2 + 1] = (f32::from(byte >> 4) - zero) * scale;
        }
    }
}

/// Benchmark-only escape hatch: `LUEYING_FORCE_SCALAR=1` disables the explicit AVX2
/// kernels so a single binary can measure scalar-vs-SIMD honestly. Cached once.
fn avx2_enabled() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CACHE.get_or_init(|| {
            std::env::var_os("LUEYING_FORCE_SCALAR").is_none()
                && std::arch::is_x86_feature_detected!("avx2")
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

#[allow(unsafe_code)]
fn dequant4_sym(
    packed: &[u8],
    scales: &[f32],
    scale_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    if avx2_enabled() {
        // SAFETY: AVX2 confirmed; each output element is an independent exact computation,
        // bit-identical to the scalar reference.
        return unsafe { dequant4_sym_avx2(packed, scales, scale_base, group_size, out) };
    }
    dequant4_sym_kernel(packed, scales, scale_base, group_size, out)
}

#[allow(unsafe_code)]
fn dequant4_asym(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    out: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    if avx2_enabled() {
        // SAFETY: AVX2 confirmed.
        return unsafe { dequant4_asym_avx2(packed, scales, zeros, meta_base, group_size, out) };
    }
    dequant4_asym_kernel(packed, scales, zeros, meta_base, group_size, out)
}

pub(crate) fn dequant4_row_slice(
    values: &[u8],
    scales: &[f32],
    zeros: Option<&[f32]>,
    row: usize,
    width: usize,
    group_size: usize,
    out: &mut [f32],
) {
    let groups = width / group_size;
    let row_bytes = width / 2;
    let packed = &values[row * row_bytes..(row + 1) * row_bytes];
    let base = row * groups;
    if let Some(zeros) = zeros {
        dequant4_asym(packed, scales, zeros, base, group_size, &mut out[..width]);
    } else {
        dequant4_sym(packed, scales, base, group_size, &mut out[..width]);
    }
}

pub(crate) fn dequant4_row(
    values: &[u8],
    scales: &[f32],
    zeros: Option<&[f32]>,
    row: usize,
    width: usize,
    group_size: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    out.resize(width, 0.0);
    dequant4_row_slice(values, scales, zeros, row, width, group_size, out);
}

fn dot4_sym_kernel(
    packed: &[u8],
    scales: &[f32],
    scale_base: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    let groups = x.len() / group_size;
    let bytes_per_group = group_size / 2;
    let mut partial = [0.0f32; 8];
    for g in 0..groups {
        let scale = scales[scale_base + g];
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let base = g * group_size;
        for (i, &byte) in input.iter().enumerate() {
            let lo = ((byte & 0x0f) as i8).wrapping_shl(4) >> 4;
            let hi = ((byte >> 4) as i8).wrapping_shl(4) >> 4;
            let even = base + i * 2;
            partial[even % 8] += x[even] * (f32::from(lo) * scale);
            partial[(even + 1) % 8] += x[even + 1] * (f32::from(hi) * scale);
        }
    }
    partial.iter().sum()
}

fn dot4_asym_kernel(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    let groups = x.len() / group_size;
    let bytes_per_group = group_size / 2;
    let mut partial = [0.0f32; 8];
    for g in 0..groups {
        let scale = scales[meta_base + g];
        let zero = zeros[meta_base + g];
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let base = g * group_size;
        for (i, &byte) in input.iter().enumerate() {
            let even = base + i * 2;
            partial[even % 8] += x[even] * ((f32::from(byte & 0x0f) - zero) * scale);
            partial[(even + 1) % 8] += x[even + 1] * ((f32::from(byte >> 4) - zero) * scale);
        }
    }
    partial.iter().sum()
}

/// Horizontal sum of 8 lanes in strict index order, matching `partial.iter().sum()`.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn hsum8_ordered(v: std::arch::x86_64::__m256) -> f32 {
    let mut lanes = [0.0f32; 8];
    std::arch::x86_64::_mm256_storeu_ps(lanes.as_mut_ptr(), v);
    lanes.iter().sum()
}

/// Bit-exact AVX2 dot over group-64 symmetric int4. Lane `l` of the accumulator receives the
/// products at positions `l, l+8, l+16, …` in ascending order, exactly as the scalar reference;
/// per element the arithmetic is `x * (f32(nibble) * scale)` with no fused multiply-add.
/// Rows whose group byte count is not a multiple of 16 fall back to the scalar kernel wholesale,
/// so within one row the evaluation order never mixes.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn dot4_sym_avx2(
    packed: &[u8],
    scales: &[f32],
    scale_base: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    use std::arch::x86_64::*;
    let bytes_per_group = group_size / 2;
    if !bytes_per_group.is_multiple_of(16) {
        return dot4_sym_kernel(packed, scales, scale_base, group_size, x);
    }
    let groups = x.len() / group_size;
    let mut acc = _mm256_setzero_ps();
    for g in 0..groups {
        let scale = scales[scale_base + g];
        let vscale = _mm256_set1_ps(scale);
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let base = g * group_size;
        for chunk in 0..bytes_per_group / 16 {
            let raw = _mm_loadu_si128(input.as_ptr().add(chunk * 16) as *const __m128i);
            let (first, second) = decode16_nibbles_sym(raw);
            let pos_base = base + chunk * 32;
            for (half, lane_off) in [(first, 0usize), (second, 16usize)] {
                for (shift, sub) in [(0usize, 0usize), (8usize, 8usize)] {
                    let part = if shift == 0 {
                        half
                    } else {
                        _mm_srli_si128(half, 8)
                    };
                    let nib = _mm256_mul_ps(widen8_i8_f32(part), vscale);
                    let xv = _mm256_loadu_ps(x.as_ptr().add(pos_base + lane_off + sub));
                    acc = _mm256_add_ps(acc, _mm256_mul_ps(xv, nib));
                }
            }
        }
    }
    hsum8_ordered(acc)
}

/// Same exact-ordering discipline as `dot4_sym_avx2`, asymmetric affine variant.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn dot4_asym_avx2(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    use std::arch::x86_64::*;
    let bytes_per_group = group_size / 2;
    if !bytes_per_group.is_multiple_of(16) {
        return dot4_asym_kernel(packed, scales, zeros, meta_base, group_size, x);
    }
    let groups = x.len() / group_size;
    let mut acc = _mm256_setzero_ps();
    for g in 0..groups {
        let scale = scales[meta_base + g];
        let zero = zeros[meta_base + g];
        let vscale = _mm256_set1_ps(scale);
        let vzero = _mm256_set1_ps(zero);
        let input = &packed[g * bytes_per_group..(g + 1) * bytes_per_group];
        let base = g * group_size;
        for chunk in 0..bytes_per_group / 16 {
            let raw = _mm_loadu_si128(input.as_ptr().add(chunk * 16) as *const __m128i);
            let (first, second) = decode16_nibbles_asym(raw);
            let pos_base = base + chunk * 32;
            for (half, lane_off) in [(first, 0usize), (second, 16usize)] {
                for (shift, sub) in [(0usize, 0usize), (8usize, 8usize)] {
                    let part = if shift == 0 {
                        half
                    } else {
                        _mm_srli_si128(half, 8)
                    };
                    let nib = _mm256_mul_ps(_mm256_sub_ps(widen8_i8_f32(part), vzero), vscale);
                    let xv = _mm256_loadu_ps(x.as_ptr().add(pos_base + lane_off + sub));
                    acc = _mm256_add_ps(acc, _mm256_mul_ps(xv, nib));
                }
            }
        }
    }
    hsum8_ordered(acc)
}

#[allow(unsafe_code)]
fn dot4_sym(packed: &[u8], scales: &[f32], scale_base: usize, group_size: usize, x: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if avx2_enabled() {
        // SAFETY: AVX2 confirmed.
        return unsafe { dot4_sym_avx2(packed, scales, scale_base, group_size, x) };
    }
    dot4_sym_kernel(packed, scales, scale_base, group_size, x)
}

#[allow(unsafe_code)]
fn dot4_asym(
    packed: &[u8],
    scales: &[f32],
    zeros: &[f32],
    meta_base: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if avx2_enabled() {
        // SAFETY: AVX2 confirmed.
        return unsafe { dot4_asym_avx2(packed, scales, zeros, meta_base, group_size, x) };
    }
    dot4_asym_kernel(packed, scales, zeros, meta_base, group_size, x)
}

pub(crate) fn dot4_row(
    values: &[u8],
    scales: &[f32],
    zeros: Option<&[f32]>,
    row: usize,
    width: usize,
    group_size: usize,
    x: &[f32],
) -> f32 {
    let groups = width / group_size;
    let row_bytes = width / 2;
    let packed = &values[row * row_bytes..(row + 1) * row_bytes];
    let base = row * groups;
    if let Some(zeros) = zeros {
        dot4_asym(packed, scales, zeros, base, group_size, x)
    } else {
        dot4_sym(packed, scales, base, group_size, x)
    }
}

impl Matrix {
    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    /// `dot(x, row) * scale[row]`, where the scale is 1 for an unquantized matrix.
    pub(crate) fn dot_row(&self, x: &[f32], row: usize, width: usize) -> f32 {
        let span = row * width..(row + 1) * width;
        match &self.inner {
            Tensor::Float(values) => dot(x, &values[span]),
            Tensor::Quantized { values, scales } => dot_i8(x, &values[span]) * scales[row],
            Tensor::Quantized4 {
                values,
                scales,
                zeros,
                group_size,
            } => dot4_row(values, scales, zeros.as_deref(), row, width, *group_size, x),
        }
    }

    /// 将 token 与位置嵌入直接写入目标行；量化值先乘行缩放，再加位置。
    pub(crate) fn embed_row(&self, index: usize, position: &[f32], out: &mut [f32]) {
        let width = out.len();
        let span = index * width..(index + 1) * width;
        match &self.inner {
            Tensor::Float(values) => {
                for ((out, &token), &position) in out.iter_mut().zip(&values[span]).zip(position) {
                    *out = token + position;
                }
            }
            Tensor::Quantized { values, scales } => {
                let scale = scales[index];
                for ((out, &token), &position) in out.iter_mut().zip(&values[span]).zip(position) {
                    *out = f32::from(token) * scale + position;
                }
            }
            Tensor::Quantized4 {
                values,
                scales,
                zeros,
                group_size,
            } => {
                if width <= 512 {
                    let mut decoded = [0.0f32; 512];
                    dequant4_row_slice(
                        values,
                        scales,
                        zeros.as_deref(),
                        index,
                        width,
                        *group_size,
                        &mut decoded[..width],
                    );
                    for ((out, &token), &position) in
                        out.iter_mut().zip(&decoded[..width]).zip(position)
                    {
                        *out = token + position;
                    }
                } else {
                    let mut decoded = vec![0.0; width];
                    dequant4_row_slice(
                        values,
                        scales,
                        zeros.as_deref(),
                        index,
                        width,
                        *group_size,
                        &mut decoded,
                    );
                    for ((out, &token), &position) in out.iter_mut().zip(&decoded).zip(position) {
                        *out = token + position;
                    }
                }
            }
        }
    }
}

dispatched! {
    /// `a · b`; see `dot_kernel`.
    fn dot = dot_kernel(a: &[f32], b: &[f32]) -> f32;
}

/// Independent accumulators rather than one running sum.
///
/// A single accumulator makes every multiply-add wait for the previous one, so the loop runs at the
/// latency of the fused multiply-add instead of its throughput and leaves most of the core idle.
/// Eight partial sums give the pipeline eight independent chains to interleave. The summation order
/// differs from a serial reduction, which is immaterial here: the result feeds a ranking, and the
/// order was never guaranteed to match the trainer's anyway.
#[inline(always)]
fn dot_kernel(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 8;
    let mut partial = [0.0f32; LANES];
    let left = a.chunks_exact(LANES);
    let right = b.chunks_exact(LANES);
    let (tail_left, tail_right) = (left.remainder(), right.remainder());
    for (x, y) in left.zip(right) {
        for lane in 0..LANES {
            partial[lane] += x[lane] * y[lane];
        }
    }
    let mut total = partial.iter().sum::<f32>();
    for (x, y) in tail_left.iter().zip(tail_right) {
        total += x * y;
    }
    total
}

/// `out[m][o] = dot(x[m], w[o]) + bias[o]`, with both operands laid out row-major so every dot
/// product runs over contiguous memory.
#[cfg(test)]
pub(crate) fn linear(
    x: &[f32],
    w: &Matrix,
    bias: &[f32],
    inputs: usize,
    outputs: usize,
) -> Vec<f32> {
    let mut out = vec![0.0; x.len() / inputs * outputs];
    linear_into(
        x,
        w,
        bias,
        inputs,
        outputs,
        &mut out,
        &mut LinearScratch::default(),
    );
    out
}

/// Reused input blocks, a widened weight row, and column-major output for parallel inference.
#[derive(Default)]
pub(crate) struct LinearScratch {
    transposed: Vec<f32>,
    row: Vec<f32>,
    columns: Vec<f32>,
}

/// `out[m][o] = dot(x[m], w[o]) * scale[o] + bias[o]`, every element bit-for-bit what `dot_row`
/// gives for that row and column.
///
/// Rows are taken eight (or four) at a time against each weight row. A single dot product is bound
/// by the latency of its two accumulator chains and pays for widening every `i8` it reads; a block
/// of rows gives the core eight or sixteen independent chains and widens each weight once for the
/// whole block. That roughly doubles the throughput of the matrix products, which are nearly all of
/// the time a decision takes. Each element still accumulates in the same eight lanes, in the same
/// order, and is reduced the same way as `dot`, so the result does not change by a single bit; the
/// unit tests compare it against the row-at-a-time loop on both quantized and float weights.
///
/// Rows left over after the blocks, fewer than four, go through `dot_row` one at a time, which is
/// as fast as a block for so few rows.
pub(crate) fn linear_into(
    x: &[f32],
    w: &Matrix,
    bias: &[f32],
    inputs: usize,
    outputs: usize,
    out: &mut [f32],
    scratch: &mut LinearScratch,
) {
    let rows = x.len() / inputs;
    let blocks = row_blocks(rows);
    let blocked: usize = blocks.clone().map(|(_, size)| size).sum();
    // Each block is stored input-major, `[input][row]`, so that one weight times the block's rows
    // is a contiguous run.
    scratch.transposed.clear();
    scratch.transposed.resize(blocked * inputs, 0.0);
    for (start, size) in blocks.clone() {
        let target = &mut scratch.transposed[start * inputs..(start + size) * inputs];
        for row in 0..size {
            let source = &x[(start + row) * inputs..(start + row + 1) * inputs];
            for (input, &value) in source.iter().enumerate() {
                target[input * size + row] = value;
            }
        }
    }
    let transposed = scratch.transposed.as_slice();
    // Only callers running inside a model pool opt in. Each worker calculates disjoint
    // output columns with the same kernel and floating-point order as the serial path.
    let workers = if blocked > ROW_BLOCK && rayon::current_thread_index().is_some() {
        rayon::current_num_threads()
    } else {
        1
    };
    if workers > 1 && outputs > 0 {
        let columns_per_job = outputs.div_ceil(workers);
        scratch.columns.resize(blocked * outputs, 0.0);
        scratch
            .columns
            .par_chunks_mut(blocked * columns_per_job)
            .enumerate()
            .for_each_init(Vec::new, |weights, (job, columns)| {
                let first = job * columns_per_job;
                for (offset, column) in columns.chunks_exact_mut(blocked).enumerate() {
                    let index = first + offset;
                    linear_column(
                        w,
                        inputs,
                        index,
                        bias[index],
                        transposed,
                        weights,
                        |row, value| {
                            column[row] = value;
                        },
                    );
                }
            });
        for (start, size) in blocks {
            for (index, column) in scratch.columns.chunks_exact(blocked).enumerate() {
                for (row, &value) in column[start..start + size].iter().enumerate() {
                    out[(start + row) * outputs + index] = value;
                }
            }
        }
    } else if blocked > 0 {
        for (index, &bias) in bias[..outputs].iter().enumerate() {
            linear_column(
                w,
                inputs,
                index,
                bias,
                transposed,
                &mut scratch.row,
                |row, value| {
                    out[row * outputs + index] = value;
                },
            );
        }
    }
    for row in blocked..rows {
        let source = &x[row * inputs..(row + 1) * inputs];
        let target = &mut out[row * outputs..(row + 1) * outputs];
        for (index, slot) in target.iter_mut().enumerate() {
            *slot = w.dot_row(source, index, inputs) + bias[index];
        }
    }
}

fn linear_column(
    w: &Matrix,
    inputs: usize,
    index: usize,
    bias: f32,
    transposed: &[f32],
    buffer: &mut Vec<f32>,
    mut write: impl FnMut(usize, f32),
) {
    let span = index * inputs..(index + 1) * inputs;
    let (weights, scale): (&[f32], Option<f32>) = match &w.inner {
        Tensor::Float(values) => (&values[span], None),
        Tensor::Quantized { values, scales } => {
            widen(&values[span], buffer);
            (buffer, Some(scales[index]))
        }
        Tensor::Quantized4 {
            values,
            scales,
            zeros,
            group_size,
        } => {
            dequant4_row(
                values,
                scales,
                zeros.as_deref(),
                index,
                inputs,
                *group_size,
                buffer,
            );
            (buffer, None)
        }
    };
    for (start, size) in row_blocks(transposed.len() / inputs) {
        let block = &transposed[start * inputs..(start + size) * inputs];
        let mut dots = [0.0f32; ROW_BLOCK];
        match size {
            ROW_BLOCK => dots = dot_block::<ROW_BLOCK>(block, weights),
            _ => dots[..HALF_BLOCK].copy_from_slice(&dot_block::<HALF_BLOCK>(block, weights)),
        }
        for (row, dot) in dots[..size].iter().enumerate() {
            let value = match scale {
                Some(scale) => dot * scale,
                None => *dot,
            };
            write(start + row, value + bias);
        }
    }
}

/// `highest + ln Σ exp(logit − highest)` over a row of logits, with the maximum and the sum taken
/// in the same order as `SentenceModel::project` takes them.
pub(crate) fn log_normalizer(logits: &[f32]) -> f32 {
    let mut highest = f32::NEG_INFINITY;
    for &logit in logits {
        highest = highest.max(logit);
    }
    let sum: f32 = logits.iter().map(|logit| (logit - highest).exp()).sum();
    highest + sum.ln()
}

/// Rows of input that `linear_into` multiplies against each weight row together.
pub(crate) const ROW_BLOCK: usize = 8;
pub(crate) const HALF_BLOCK: usize = ROW_BLOCK / 2;

/// `(first row, rows)` of each block: as many full blocks as fit, then one half block if four or
/// more rows remain. Whatever is left is fewer than four rows and is not blocked.
pub(crate) fn row_blocks(rows: usize) -> impl Iterator<Item = (usize, usize)> + Clone {
    let full = rows / ROW_BLOCK;
    let half = usize::from(rows % ROW_BLOCK >= HALF_BLOCK);
    (0..full)
        .map(|block| (block * ROW_BLOCK, ROW_BLOCK))
        .chain((0..half).map(move |_| (full * ROW_BLOCK, HALF_BLOCK)))
}

dispatched! {
    /// `R` dot products against rows stored input-major; see `dot_block_kernel`.
    #[inline(never)]
    fn dot_block<const R: usize> = dot_block_kernel(block: &[f32], weights: &[f32]) -> [f32; R];
}

/// `R` dot products of one weight row against `R` input rows stored input-major.
///
/// Row `r` accumulates exactly as `dot` would on its own: lane `l` of eight sums the products at
/// inputs `l, l + 8, l + 16, …` in that order, the lanes are summed first to last, and the inputs
/// past the last multiple of eight are added after that, one at a time. Only the interleaving of
/// independent sums differs, and that interleaving is what lets them run in parallel.
#[inline(always)]
fn dot_block_kernel<const R: usize>(block: &[f32], weights: &[f32]) -> [f32; R] {
    const LANES: usize = 8;
    let mut partial = [[0.0f32; R]; LANES];
    for (inputs, weights) in block
        .chunks_exact(LANES * R)
        .zip(weights.chunks_exact(LANES))
    {
        for lane in 0..LANES {
            let weight = weights[lane];
            for row in 0..R {
                partial[lane][row] += inputs[lane * R + row] * weight;
            }
        }
    }
    let tail = weights.len() / LANES * LANES;
    let mut dots = [0.0f32; R];
    for (row, dot) in dots.iter_mut().enumerate() {
        let lanes: [f32; LANES] = std::array::from_fn(|lane| partial[lane][row]);
        let mut total = lanes.iter().sum::<f32>();
        for (input, weight) in weights.iter().enumerate().skip(tail) {
            total += block[input * R + row] * weight;
        }
        *dot = total;
    }
    dots
}

dispatched! {
    /// `a · b` over quantized weights; see `dot_i8_kernel`.
    fn dot_i8 = dot_i8_kernel(a: &[f32], b: &[i8]) -> f32;
}

#[inline(always)]
fn widen_kernel(values: &[i8], out: &mut Vec<f32>) {
    out.clear();
    out.extend(values.iter().map(|&value| f32::from(value)));
}

dispatched! {
    /// 把一行量化权重扩成 `f32`,写进 `out`。
    fn widen = widen_kernel(values: &[i8], out: &mut Vec<f32>);
}

/// The quantized counterpart of `dot`, with the same eight independent accumulators and the same
/// reason for them. The row's scale is applied by the caller, once, rather than to every value:
/// that is the whole point of keeping the weights as `i8`.
#[inline(always)]
fn dot_i8_kernel(a: &[f32], b: &[i8]) -> f32 {
    const LANES: usize = 8;
    let mut partial = [0.0f32; LANES];
    let left = a.chunks_exact(LANES);
    let right = b.chunks_exact(LANES);
    let (tail_left, tail_right) = (left.remainder(), right.remainder());
    for (x, y) in left.zip(right) {
        for lane in 0..LANES {
            partial[lane] += x[lane] * f32::from(y[lane]);
        }
    }
    let mut total = partial.iter().sum::<f32>();
    for (x, y) in tail_left.iter().zip(tail_right) {
        total += x * f32::from(*y);
    }
    total
}

#[cfg(test)]
pub(crate) fn layer_norm(x: &[f32], weight: &[f32], bias: &[f32], width: usize) -> Vec<f32> {
    let mut out = vec![0.0; x.len()];
    layer_norm_into(x, weight, bias, width, &mut out);
    out
}

pub(crate) fn layer_norm_into(
    x: &[f32],
    weight: &[f32],
    bias: &[f32],
    width: usize,
    out: &mut [f32],
) {
    for (source, target) in x.chunks_exact(width).zip(out.chunks_exact_mut(width)) {
        let mean = source.iter().sum::<f32>() / width as f32;
        let variance = source
            .iter()
            .map(|value| (value - mean) * (value - mean))
            .sum::<f32>()
            / width as f32;
        let inverse = 1.0 / (variance + 1e-5).sqrt();
        for (index, slot) in target.iter_mut().enumerate() {
            *slot = (source[index] - mean) * inverse * weight[index] + bias[index];
        }
    }
}

/// 按最终大小拆分，新增 K、V 直接写入已有可见前缀之后。
#[cfg(test)]
pub(crate) fn split_qkv(
    qkv: &[f32],
    rows: usize,
    n_embd: usize,
    prefix_keys: &[f32],
    prefix_values: &[f32],
) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    split_qkv_with_suffix(qkv, rows, n_embd, prefix_keys, prefix_values, None)
}

/// 可选末行与旧前缀一起写入最终 K、V，不生成连续的临时前缀。
#[cfg(test)]
pub(crate) fn split_qkv_with_suffix(
    qkv: &[f32],
    rows: usize,
    n_embd: usize,
    prefix_keys: &[f32],
    prefix_values: &[f32],
    suffix: Option<(&[f32], &[f32])>,
) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let mut query = Vec::with_capacity(rows * n_embd);
    let (keys, values) = split_qkv_with_suffix_into(
        qkv,
        rows,
        n_embd,
        prefix_keys,
        prefix_values,
        suffix,
        &mut query,
    );
    (query, keys, values)
}

/// 把 query 写入调用者提供的 scratch，并按既有顺序返回最终 K、V。
pub(crate) fn split_qkv_with_suffix_into(
    qkv: &[f32],
    rows: usize,
    n_embd: usize,
    prefix_keys: &[f32],
    prefix_values: &[f32],
    suffix: Option<(&[f32], &[f32])>,
    query: &mut Vec<f32>,
) -> (Vec<f32>, Vec<f32>) {
    let (last_keys, last_values) = suffix.unwrap_or((&[], &[]));
    let width = rows * n_embd;
    query.clear();
    query.reserve(width);
    let mut k = Vec::with_capacity(prefix_keys.len() + last_keys.len() + width);
    let mut v = Vec::with_capacity(prefix_values.len() + last_values.len() + width);
    k.extend_from_slice(prefix_keys);
    v.extend_from_slice(prefix_values);
    k.extend_from_slice(last_keys);
    v.extend_from_slice(last_values);
    for row in 0..rows {
        let source = &qkv[row * 3 * n_embd..(row + 1) * 3 * n_embd];
        query.extend_from_slice(&source[..n_embd]);
        k.extend_from_slice(&source[n_embd..2 * n_embd]);
        v.extend_from_slice(&source[2 * n_embd..]);
    }
    (k, v)
}

/// The exact GELU, matching `torch.nn.functional.gelu` with its default settings. The tanh
/// approximation is a different function and the model was not trained with it.
pub(crate) fn gelu(x: f32) -> f32 {
    0.5 * x * (1.0 + erf(x * std::f32::consts::FRAC_1_SQRT_2))
}

/// `torch.nn.functional.gelu(approximate="tanh")`, used by the 8M keystroke model.
pub(crate) fn gelu_tanh(x: f32) -> f32 {
    0.5 * x * (1.0 + ((2.0 / std::f32::consts::PI).sqrt() * (x + 0.044_715 * x * x * x)).tanh())
}

/// Abramowitz and Stegun 7.1.26, whose error stays below 1.5e-7 across the range.
pub(crate) fn erf(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    sign * (1.0 - poly * (-x * x).exp())
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    fn nibble_data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 37 + 11) as u8).collect()
    }

    #[test]
    fn avx2_dequant4_matches_scalar_bit_for_bit() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        for width in [64usize, 256, 1024] {
            let packed = nibble_data(width / 2);
            let scales: Vec<f32> = (0..width / 64).map(|g| 0.01 + g as f32 * 0.003).collect();
            let zeros: Vec<f32> = (0..width / 64).map(|g| 7.0 + (g % 3) as f32).collect();
            for row in [0usize, 1] {
                let base = row * width / 64;
                let (mut got, mut want) = (vec![0.0; width], vec![0.0; width]);
                #[allow(unsafe_code)]
                unsafe {
                    dequant4_sym_avx2(&packed, &scales, 0, 64, &mut got);
                }
                dequant4_sym_kernel(&packed, &scales, 0, 64, &mut want);
                assert_eq!(
                    got.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    want.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "sym width {width}"
                );
                #[allow(unsafe_code)]
                unsafe {
                    dequant4_asym_avx2(&packed, &scales, &zeros, 0, 64, &mut got);
                }
                dequant4_asym_kernel(&packed, &scales, &zeros, 0, 64, &mut want);
                assert_eq!(
                    got.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    want.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "asym width {width}"
                );
                let _ = base;
            }
        }
    }

    #[test]
    fn avx2_dot4_matches_scalar_bit_for_bit() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        for width in [64usize, 256, 1024] {
            let packed = nibble_data(width / 2);
            let scales: Vec<f32> = (0..width / 64).map(|g| 0.01 + g as f32 * 0.003).collect();
            let zeros: Vec<f32> = (0..width / 64).map(|g| 7.0 + (g % 3) as f32).collect();
            let x: Vec<f32> = (0..width)
                .map(|i| ((i * 53 % 101) as f32 - 50.0) / 11.0)
                .collect();
            #[allow(unsafe_code)]
            let got_sym = unsafe { dot4_sym_avx2(&packed, &scales, 0, 64, &x) };
            let want_sym = dot4_sym_kernel(&packed, &scales, 0, 64, &x);
            assert_eq!(
                got_sym.to_bits(),
                want_sym.to_bits(),
                "dot sym width {width}: {got_sym} vs {want_sym}"
            );
            #[allow(unsafe_code)]
            let got_asym = unsafe { dot4_asym_avx2(&packed, &scales, &zeros, 0, 64, &x) };
            let want_asym = dot4_asym_kernel(&packed, &scales, &zeros, 0, 64, &x);
            assert_eq!(
                got_asym.to_bits(),
                want_asym.to_bits(),
                "dot asym width {width}: {got_asym} vs {want_asym}"
            );
        }
    }

    #[test]
    fn dot4_dispatch_uses_avx2_and_matches() {
        for width in [64usize, 256, 1024] {
            let packed = nibble_data(width / 2);
            let scales: Vec<f32> = (0..width / 64).map(|g| 0.02 + g as f32 * 0.001).collect();
            let x: Vec<f32> = (0..width)
                .map(|i| ((i * 29 % 89) as f32 - 44.0) / 13.0)
                .collect();
            assert_eq!(
                dot4_sym(&packed, &scales, 0, 64, &x).to_bits(),
                dot4_sym_kernel(&packed, &scales, 0, 64, &x).to_bits()
            );
            let (mut got, mut want) = (vec![0.0; width], vec![0.0; width]);
            dequant4_sym(&packed, &scales, 0, 64, &mut got);
            dequant4_sym_kernel(&packed, &scales, 0, 64, &mut want);
            assert_eq!(got, want);
        }
    }

    #[test]
    fn dispatched_kernels_match_the_baseline_bit_for_bit() {
        const WIDTH: usize = 133;
        let float = |seed: usize| ((seed * 37 % 101) as f32 - 50.0) / 7.0;
        let a: Vec<f32> = (0..WIDTH).map(float).collect();
        let b: Vec<f32> = (0..WIDTH).map(|i| float(i + 11)).collect();
        let q: Vec<i8> = (0..WIDTH)
            .map(|i| (i * 53 % 255) as i32 - 127)
            .map(|v| v as i8)
            .collect();
        let block: Vec<f32> = (0..WIDTH * ROW_BLOCK).map(|i| float(i + 5)).collect();

        assert_eq!(dot(&a, &b).to_bits(), dot_kernel(&a, &b).to_bits());
        assert_eq!(dot_i8(&a, &q).to_bits(), dot_i8_kernel(&a, &q).to_bits());
        assert_eq!(
            dot_block::<ROW_BLOCK>(&block, &b).map(f32::to_bits),
            dot_block_kernel::<ROW_BLOCK>(&block, &b).map(f32::to_bits)
        );
        let (mut got, mut want) = (Vec::new(), Vec::new());
        widen(&q, &mut got);
        widen_kernel(&q, &mut want);
        assert_eq!(got, want);
    }
}
