//! ARMv7 NEON integer IDCT (8x8 and 4x4) for `zune-jpeg`.
//!
//! Uses the exact same fixed-point constants, rounding biases, shifts, and
//! clamping as `scalar::idct_int` and `scalar::idct4x4`, producing bit-exact
//! output across all inputs. On `target_arch = "arm"` (compiled with
//! `-C target-feature=+neon`), both passes run in-register across `q0..q15`
//! with zero stack spills using stable `core::arch::asm!`.

#![allow(dead_code)]

#[cfg(target_arch = "arm")]
use super::scalar::idct_int_1x1;

const SCALE_BITS: i32 = 512 + 65536 + (128 << 17);

#[cfg(target_arch = "arm")]
#[repr(align(16))]
struct Constants([i32; 12]);

#[cfg(target_arch = "arm")]
static IDCT_CONSTS: Constants = Constants([
    2217, -7567,    // d0[0], d0[1]
    3135, 4816,     // d1[0], d1[1]
    1223, 8410,     // d2[0], d2[1]
    12586, 6149,    // d3[0], d3[1]
    -3685, -10497,  // d4[0], d4[1]
    -8034, -1597,   // d5[0], d5[1]
]);

/// Execute one 8-row x 4-column 1D IDCT pass in ARMv7 NEON registers `q8..q15`,
/// transpose the top 4x4 (`q8..q11`) and bottom 4x4 (`q12..q15`) in-register,
/// and store the 8 resulting 4-element rows into `dst_top` (stride `dst_stride`
/// bytes) and `dst_bot` (stride `dst_stride` bytes).
#[cfg(target_arch = "arm")]
#[inline(always)]
unsafe fn idct_pass1_4cols_neon(
    src_col: *const i32,
    dst_top: *mut i32,
    dst_bot: *mut i32,
) {
    let cptr = IDCT_CONSTS.0.as_ptr();
    let bias: i32 = 512;
    let src_stride: usize = 32; // 8 * sizeof(i32)
    let dst_stride: usize = 32; // 8 * sizeof(i32)
    core::arch::asm!(
        // Load 12 DCT constants into d0..d5 (q0..q2) and bias into q3
        "vld1.32 {{d0, d1, d2, d3}}, [{cptr}]!",
        "vld1.32 {{d4, d5}}, [{cptr}]",
        "vdup.32 q3, {bias}",

        // Load 8 rows x 4 lanes from strided input into q8..q15
        "vld1.32 {{d16, d17}}, [{src}], {sstride}",
        "vld1.32 {{d18, d19}}, [{src}], {sstride}",
        "vld1.32 {{d20, d21}}, [{src}], {sstride}",
        "vld1.32 {{d22, d23}}, [{src}], {sstride}",
        "vld1.32 {{d24, d25}}, [{src}], {sstride}",
        "vld1.32 {{d26, d27}}, [{src}], {sstride}",
        "vld1.32 {{d28, d29}}, [{src}], {sstride}",
        "vld1.32 {{d30, d31}}, [{src}]",

        // Even part: q8=r0, q10=r2, q12=r4, q14=r6 -> x0=q8, x1=q10, x2=q12, x3=q14
        "vadd.i32 q4, q10, q14",
        "vmul.i32 q4, q4, d0[0]",
        "vmov q5, q4",
        "vmla.i32 q5, q14, d0[1]",
        "vmla.i32 q4, q10, d1[0]",
        "vadd.i32 q6, q8, q12",
        "vsub.i32 q7, q8, q12",
        "vshl.i32 q6, q6, #12",
        "vshl.i32 q7, q7, #12",
        "vadd.i32 q6, q6, q3",
        "vadd.i32 q7, q7, q3",
        "vadd.i32 q8, q6, q4",
        "vsub.i32 q14, q6, q4",
        "vadd.i32 q10, q7, q5",
        "vsub.i32 q12, q7, q5",

        // Odd part: q9=r1(t3), q11=r3(t2), q13=r5(t1), q15=r7(t0)
        "vadd.i32 q4, q15, q11",
        "vadd.i32 q5, q13, q9",
        "vadd.i32 q6, q15, q9",
        "vadd.i32 q7, q13, q11",
        "vmul.i32 q15, q15, d2[0]",
        "vmul.i32 q13, q13, d2[1]",
        "vmul.i32 q11, q11, d3[0]",
        "vmul.i32 q9, q9, d3[1]",
        "vmla.i32 q15, q4, d5[0]",
        "vmla.i32 q11, q4, d5[0]",
        "vmla.i32 q13, q5, d5[1]",
        "vmla.i32 q9, q5, d5[1]",
        "vadd.i32 q4, q4, q5",
        "vmul.i32 q4, q4, d1[1]",
        "vmov q5, q4",
        "vmla.i32 q4, q6, d4[0]",
        "vmla.i32 q5, q7, d4[1]",
        "vadd.i32 q9, q9, q4",
        "vadd.i32 q15, q15, q4",
        "vadd.i32 q11, q11, q5",
        "vadd.i32 q13, q13, q5",

        // Butterfly + >> 10
        "vadd.i32 q4, q8, q9",
        "vsub.i32 q5, q8, q9",
        "vadd.i32 q6, q10, q11",
        "vsub.i32 q7, q10, q11",
        "vshr.s32 q8, q4, #10",
        "vshr.s32 q9, q6, #10",
        "vshr.s32 q4, q7, #10",
        "vshr.s32 q5, q5, #10",

        "vadd.i32 q6, q12, q13",
        "vsub.i32 q7, q12, q13",
        "vadd.i32 q10, q14, q15",
        "vsub.i32 q11, q14, q15",
        "vshr.s32 q12, q11, #10",
        "vshr.s32 q13, q7, #10",
        "vshr.s32 q11, q10, #10",
        "vshr.s32 q10, q6, #10",
        "vmov q14, q4",
        "vmov q15, q5",

        // Transpose top 4x4 (q8..q11 = d16..d23) in-register
        "vtrn.32 q8, q9",
        "vtrn.32 q10, q11",
        "vswp d17, d20",
        "vswp d19, d22",

        // Store transposed top 4x4 (cols 0..3 of rows 0..3 -> rows 0..3 cols 0..3 of tmp)
        "vst1.32 {{d16, d17}}, [{dtop}], {dstride}",
        "vst1.32 {{d18, d19}}, [{dtop}], {dstride}",
        "vst1.32 {{d20, d21}}, [{dtop}], {dstride}",
        "vst1.32 {{d22, d23}}, [{dtop}]",

        // Transpose bottom 4x4 (q12..q15 = d24..d31) in-register
        "vtrn.32 q12, q13",
        "vtrn.32 q14, q15",
        "vswp d25, d28",
        "vswp d27, d30",

        // Store transposed bottom 4x4
        "vst1.32 {{d24, d25}}, [{dbot}], {dstride}",
        "vst1.32 {{d26, d27}}, [{dbot}], {dstride}",
        "vst1.32 {{d28, d29}}, [{dbot}], {dstride}",
        "vst1.32 {{d30, d31}}, [{dbot}]",

        cptr = inout(reg) cptr => _,
        src = inout(reg) src_col => _,
        dtop = inout(reg) dst_top => _,
        dbot = inout(reg) dst_bot => _,
        bias = in(reg) bias,
        sstride = in(reg) src_stride,
        dstride = in(reg) dst_stride,
        out("q0") _, out("q1") _, out("q2") _, out("q3") _,
        out("q4") _, out("q5") _, out("q6") _, out("q7") _,
        out("q8") _, out("q9") _, out("q10") _, out("q11") _,
        out("q12") _, out("q13") _, out("q14") _, out("q15") _,
        options(nostack),
    );
}

/// Execute Pass 2 on 4 transposed columns (= 4 output rows of 8 pixels each),
/// shift by 17 with `SCALE_BITS`, clamp `[0, 255]`, transpose each 4x4 half,
/// narrow `i32 -> i16`, and write 4 output rows into `out_ptr` with `out_stride`
/// bytes between consecutive rows.
#[cfg(target_arch = "arm")]
#[inline(always)]
unsafe fn idct_pass2_4rows_neon(
    src_col: *const i32,
    out_ptr: *mut i16,
    out_stride_bytes: usize,
) {
    let cptr = IDCT_CONSTS.0.as_ptr();
    let bias: i32 = SCALE_BITS;
    let src_stride: usize = 32; // 8 * sizeof(i32)
    core::arch::asm!(
        "vld1.32 {{d0, d1, d2, d3}}, [{cptr}]!",
        "vld1.32 {{d4, d5}}, [{cptr}]",
        "vdup.32 q3, {bias}",

        // Load 8 transposed rows x 4 lanes into q8..q15
        "vld1.32 {{d16, d17}}, [{src}], {sstride}",
        "vld1.32 {{d18, d19}}, [{src}], {sstride}",
        "vld1.32 {{d20, d21}}, [{src}], {sstride}",
        "vld1.32 {{d22, d23}}, [{src}], {sstride}",
        "vld1.32 {{d24, d25}}, [{src}], {sstride}",
        "vld1.32 {{d26, d27}}, [{src}], {sstride}",
        "vld1.32 {{d28, d29}}, [{src}], {sstride}",
        "vld1.32 {{d30, d31}}, [{src}]",

        // Even part
        "vadd.i32 q4, q10, q14",
        "vmul.i32 q4, q4, d0[0]",
        "vmov q5, q4",
        "vmla.i32 q5, q14, d0[1]",
        "vmla.i32 q4, q10, d1[0]",
        "vadd.i32 q6, q8, q12",
        "vsub.i32 q7, q8, q12",
        "vshl.i32 q6, q6, #12",
        "vshl.i32 q7, q7, #12",
        "vadd.i32 q6, q6, q3",
        "vadd.i32 q7, q7, q3",
        "vadd.i32 q8, q6, q4",
        "vsub.i32 q14, q6, q4",
        "vadd.i32 q10, q7, q5",
        "vsub.i32 q12, q7, q5",

        // Odd part
        "vadd.i32 q4, q15, q11",
        "vadd.i32 q5, q13, q9",
        "vadd.i32 q6, q15, q9",
        "vadd.i32 q7, q13, q11",
        "vmul.i32 q15, q15, d2[0]",
        "vmul.i32 q13, q13, d2[1]",
        "vmul.i32 q11, q11, d3[0]",
        "vmul.i32 q9, q9, d3[1]",
        "vmla.i32 q15, q4, d5[0]",
        "vmla.i32 q11, q4, d5[0]",
        "vmla.i32 q13, q5, d5[1]",
        "vmla.i32 q9, q5, d5[1]",
        "vadd.i32 q4, q4, q5",
        "vmul.i32 q4, q4, d1[1]",
        "vmov q5, q4",
        "vmla.i32 q4, q6, d4[0]",
        "vmla.i32 q5, q7, d4[1]",
        "vadd.i32 q9, q9, q4",
        "vadd.i32 q15, q15, q4",
        "vadd.i32 q11, q11, q5",
        "vadd.i32 q13, q13, q5",

        // Butterfly + >> 17 + clamp [0, 255]
        "vmov.i32 q0, #0",
        "vmov.i32 q1, #255",

        "vadd.i32 q4, q8, q9",
        "vsub.i32 q5, q8, q9",
        "vadd.i32 q6, q10, q11",
        "vsub.i32 q7, q10, q11",
        "vshr.s32 q8, q4, #17",
        "vshr.s32 q9, q6, #17",
        "vshr.s32 q4, q7, #17",
        "vshr.s32 q5, q5, #17",

        "vadd.i32 q6, q12, q13",
        "vsub.i32 q7, q12, q13",
        "vadd.i32 q10, q14, q15",
        "vsub.i32 q11, q14, q15",
        "vshr.s32 q12, q11, #17",
        "vshr.s32 q13, q7, #17",
        "vshr.s32 q11, q10, #17",
        "vshr.s32 q10, q6, #17",
        "vmov q14, q4",
        "vmov q15, q5",

        "vmax.s32 q8, q8, q0",   "vmin.s32 q8, q8, q1",
        "vmax.s32 q9, q9, q0",   "vmin.s32 q9, q9, q1",
        "vmax.s32 q10, q10, q0", "vmin.s32 q10, q10, q1",
        "vmax.s32 q11, q11, q0", "vmin.s32 q11, q11, q1",
        "vmax.s32 q12, q12, q0", "vmin.s32 q12, q12, q1",
        "vmax.s32 q13, q13, q0", "vmin.s32 q13, q13, q1",
        "vmax.s32 q14, q14, q0", "vmin.s32 q14, q14, q1",
        "vmax.s32 q15, q15, q0", "vmin.s32 q15, q15, q1",

        // Transpose top 4x4 (cols 0..3 of the 4 output rows) and bottom 4x4 (cols 4..7)
        "vtrn.32 q8, q9",
        "vtrn.32 q10, q11",
        "vswp d17, d20",
        "vswp d19, d22",

        "vtrn.32 q12, q13",
        "vtrn.32 q14, q15",
        "vswp d25, d28",
        "vswp d27, d30",

        // Narrow i32 -> i16 and interleave each row's low 4 (q8..q11) + high 4 (q12..q15)
        "vmovn.i32 d0, q8",  "vmovn.i32 d1, q12",
        "vmovn.i32 d2, q9",  "vmovn.i32 d3, q13",
        "vmovn.i32 d4, q10", "vmovn.i32 d5, q14",
        "vmovn.i32 d6, q11", "vmovn.i32 d7, q15",

        "vst1.16 {{d0, d1}}, [{out}], {ostride}",
        "vst1.16 {{d2, d3}}, [{out}], {ostride}",
        "vst1.16 {{d4, d5}}, [{out}], {ostride}",
        "vst1.16 {{d6, d7}}, [{out}]",

        cptr = inout(reg) cptr => _,
        src = inout(reg) src_col => _,
        out = inout(reg) out_ptr => _,
        bias = in(reg) bias,
        sstride = in(reg) src_stride,
        ostride = in(reg) out_stride_bytes,
        out("q0") _, out("q1") _, out("q2") _, out("q3") _,
        out("q4") _, out("q5") _, out("q6") _, out("q7") _,
        out("q8") _, out("q9") _, out("q10") _, out("q11") _,
        out("q12") _, out("q13") _, out("q14") _, out("q15") _,
        options(nostack),
    );
}

#[cfg(target_arch = "arm")]
pub fn idct_arm_simd(in_vector: &mut [i32; 64], out_vector: &mut [i16], stride: usize) {
    // Fast DC-only check via 128-bit NEON bitwise-OR reduction across all 63 AC coefficients.
    let ac_lo: u32;
    let ac_hi: u32;
    unsafe {
        core::arch::asm!(
            "vld1.32 {{d0, d1, d2, d3}}, [{ptr}]!",
            "vmov.i32 d4, #0",
            "vext.32 d0, d0, d4, #1", // drop lane 0 (DC), keep lane 1 (AC1) + 0
            "vorr q0, q0, q1",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]!",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vld1.32 {{d2, d3, d4, d5}}, [{ptr}]",
            "vorr q0, q0, q1",
            "vorr q0, q0, q2",
            "vorr d0, d0, d1",
            "vmov {lo}, {hi}, d0",
            ptr = inout(reg) in_vector.as_ptr() => _,
            lo = out(reg) ac_lo,
            hi = out(reg) ac_hi,
            out("q0") _, out("q1") _, out("q2") _,
            options(nostack, readonly),
        );
    }
    if (ac_lo | ac_hi) == 0 {
        return idct_int_1x1(in_vector, out_vector, stride);
    }

    assert!(out_vector.len() >= stride * 7 + 8);
    let mut tmp = [0i32; 64];
    unsafe {
        // Pass 1 (vertical) on columns 0..3 -> transposed into tmp[0..32] (rows 0..3 of tmp)
        // Wait: top 4x4 of cols 0..3 is (rows 0..3, cols 0..3) -> transposed = tmp[0..32] cols 0..3
        //       bot 4x4 of cols 0..3 is (rows 4..7, cols 0..3) -> transposed = tmp[0..32] cols 4..7
        idct_pass1_4cols_neon(
            in_vector.as_ptr(),
            tmp.as_mut_ptr(),
            tmp.as_mut_ptr().add(4),
        );
        // Pass 1 (vertical) on columns 4..7 -> transposed into tmp[32..64] (rows 4..7 of tmp)
        idct_pass1_4cols_neon(
            in_vector.as_ptr().add(4),
            tmp.as_mut_ptr().add(32),
            tmp.as_mut_ptr().add(36),
        );
        // Pass 2 (horizontal): tmp is transposed, so column c of tmp is row c after pass 1!
        // Cols 0..3 of tmp -> output rows 0..3; Cols 4..7 of tmp -> output rows 4..7.
        let stride_bytes = stride * core::mem::size_of::<i16>();
        idct_pass2_4rows_neon(tmp.as_ptr(), out_vector.as_mut_ptr(), stride_bytes);
        idct_pass2_4rows_neon(
            tmp.as_ptr().add(4),
            out_vector.as_mut_ptr().add(stride * 4),
            stride_bytes,
        );
    }
}

#[cfg(target_arch = "arm")]
pub fn idct_arm_simd_4x4(in_vector: &mut [i32; 64], out_vector: &mut [i16], stride: usize) {
    // Only the top-left 4x4 coefficients are non-zero; columns 4..7 are all zero,
    // so Pass 1 only needs to transform columns 0..3 into tmp[0..32] while tmp[32..64] stays 0.
    assert!(out_vector.len() >= stride * 7 + 8);
    let mut tmp = [0i32; 64];
    unsafe {
        idct_pass1_4cols_neon(
            in_vector.as_ptr(),
            tmp.as_mut_ptr(),
            tmp.as_mut_ptr().add(4),
        );
        let stride_bytes = stride * core::mem::size_of::<i16>();
        idct_pass2_4rows_neon(tmp.as_ptr(), out_vector.as_mut_ptr(), stride_bytes);
        idct_pass2_4rows_neon(
            tmp.as_ptr().add(4),
            out_vector.as_mut_ptr().add(stride * 4),
            stride_bytes,
        );
    }
}

#[cfg(not(target_arch = "arm"))]
pub fn idct_arm_simd(in_vector: &mut [i32; 64], out_vector: &mut [i16], stride: usize) {
    super::scalar::idct_int(in_vector, out_vector, stride);
}

#[cfg(not(target_arch = "arm"))]
pub fn idct_arm_simd_4x4(in_vector: &mut [i32; 64], out_vector: &mut [i16], stride: usize) {
    super::scalar::idct4x4(in_vector, out_vector, stride);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::idct::scalar::{idct4x4, idct_int};

    fn next_rand(state: &mut u64) -> i32 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((*state >> 32) as i16) as i32 >> 4
    }

    #[test]
    fn arm_simd_idct_8x8_matches_scalar_bit_exact() {
        let mut rng = 0x1234_5678_9abc_def0u64;
        for case in 0..256 {
            let mut coeff_ref = [0i32; 64];
            match case {
                0 => {}
                1 => coeff_ref[0] = 1024,
                2 => coeff_ref[0] = -1024,
                3 => coeff_ref = [10; 64],
                4 => {
                    coeff_ref[0] = 255;
                    coeff_ref[63] = -256;
                }
                5 => coeff_ref[1] = 1,
                6 => coeff_ref[2] = -1,
                7 => coeff_ref[8] = 1,
                _ => {
                    for v in &mut coeff_ref {
                        *v = next_rand(&mut rng);
                    }
                }
            }
            let mut coeff_simd = coeff_ref;
            let stride = if case % 3 == 0 { 8 } else { 16 };
            let mut out_ref = vec![0i16; stride * 8];
            let mut out_simd = vec![0i16; stride * 8];
            idct_int(&mut coeff_ref, &mut out_ref, stride);
            idct_arm_simd(&mut coeff_simd, &mut out_simd, stride);
            assert_eq!(out_ref, out_simd, "8x8 mismatch on case {case}");
        }
    }

    #[test]
    fn arm_simd_idct_4x4_matches_scalar_bit_exact() {
        let mut rng = 0xfedc_ba98_7654_3210u64;
        for case in 0..256 {
            let mut coeff_ref = [0i32; 64];
            for r in 0..4 {
                for c in 0..4 {
                    coeff_ref[r * 8 + c] = next_rand(&mut rng);
                }
            }
            let mut coeff_simd = coeff_ref;
            let stride = if case % 2 == 0 { 8 } else { 16 };
            let mut out_ref = vec![0i16; stride * 8];
            let mut out_simd = vec![0i16; stride * 8];
            idct4x4(&mut coeff_ref, &mut out_ref, stride);
            idct_arm_simd_4x4(&mut coeff_simd, &mut out_simd, stride);
            assert_eq!(out_ref, out_simd, "4x4 mismatch on case {case}");
        }
    }
}
