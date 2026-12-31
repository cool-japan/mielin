//! RISC-V Vector Extension (RVV) intrinsics for tensor operations
//!
//! RVV provides scalable vector processing with variable-length vectors.
//! Vector length is determined by hardware at runtime via VLEN.
//! This module implements hardware-accelerated tensor operations for RISC-V.
//!
//! Key features:
//! - Vector-length agnostic programming (like ARM SVE)
//! - Predicated operations via mask registers
//! - Rich reduction operations
//! - Gather/scatter memory access
//!
//! # Implementation notes
//!
//! Every kernel is a strip-mined loop: each pass asks the hardware how many of the
//! remaining elements it will take (`vsetvli`), processes exactly that many, and
//! advances. The tail is just a shorter final pass, so no scalar clean-up loop is
//! needed and results do not depend on VLEN.
//!
//! Reductions thread the running result through element 0 of the reduction operand,
//! so no pass ever reads a vector register it did not write itself.
//!
//! The V extension is enabled per `asm!` block with `.option arch, +v`. This keeps the
//! module free of unstable `target_feature`s and lets it build for riscv64 targets
//! whose baseline lacks V; callers remain responsible for checking hardware support.

/// Dot product of `len` elements starting at `a` and `b`.
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. Both pointers must be valid
/// for reading `len` elements.
#[cfg(target_arch = "riscv64")]
#[inline]
unsafe fn dot_raw(a: *const f32, b: *const f32, len: usize) -> f32 {
    let mut acc = 0.0f32;
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vle32.v v1, ({b})",
            "vfmul.vv v0, v0, v1",
            "vfmv.s.f v2, {acc}",
            "vfredusum.vs v2, v0, v2",
            "vfmv.f.s {acc}, v2",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.add(done),
            b = in(reg) b.add(done),
            acc = inout(freg) acc,
            out("v0") _,
            out("v1") _,
            out("v2") _,
            options(nostack, readonly),
        );
        done += vl;
    }
    acc
}

/// RVV-optimized dot product
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. All slices must have equal length.
#[cfg(target_arch = "riscv64")]
pub unsafe fn dot_rvv(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());

    dot_raw(a.as_ptr(), b.as_ptr(), a.len())
}

/// RVV-optimized element-wise addition
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. All slices must have equal length.
#[cfg(target_arch = "riscv64")]
pub unsafe fn add_rvv(a: &[f32], b: &[f32], result: &mut [f32]) {
    debug_assert_eq!(a.len(), b.len());
    debug_assert_eq!(a.len(), result.len());

    let len = a.len();
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vle32.v v1, ({b})",
            "vfadd.vv v0, v0, v1",
            "vse32.v v0, ({r})",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            b = in(reg) b.as_ptr().add(done),
            r = in(reg) result.as_mut_ptr().add(done),
            out("v0") _,
            out("v1") _,
            options(nostack),
        );
        done += vl;
    }
}

/// RVV-optimized element-wise multiplication
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. All slices must have equal length.
#[cfg(target_arch = "riscv64")]
pub unsafe fn mul_rvv(a: &[f32], b: &[f32], result: &mut [f32]) {
    debug_assert_eq!(a.len(), b.len());
    debug_assert_eq!(a.len(), result.len());

    let len = a.len();
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vle32.v v1, ({b})",
            "vfmul.vv v0, v0, v1",
            "vse32.v v0, ({r})",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            b = in(reg) b.as_ptr().add(done),
            r = in(reg) result.as_mut_ptr().add(done),
            out("v0") _,
            out("v1") _,
            options(nostack),
        );
        done += vl;
    }
}

/// RVV-optimized row-major matrix-vector multiplication
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. Matrix length must equal
/// rows * cols, vector length must equal cols, and result length must equal rows.
#[cfg(target_arch = "riscv64")]
pub unsafe fn matvec_rvv(
    matrix: &[f32],
    vector: &[f32],
    result: &mut [f32],
    rows: usize,
    cols: usize,
) {
    debug_assert_eq!(matrix.len(), rows * cols);
    debug_assert_eq!(vector.len(), cols);
    debug_assert_eq!(result.len(), rows);

    for (i, out) in result.iter_mut().enumerate().take(rows) {
        *out = dot_raw(matrix.as_ptr().add(i * cols), vector.as_ptr(), cols);
    }
}

/// RVV-optimized fused multiply-add: result = a * b + c
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. All slices must have equal length.
#[cfg(target_arch = "riscv64")]
pub unsafe fn fma_rvv(a: &[f32], b: &[f32], c: &[f32], result: &mut [f32]) {
    debug_assert_eq!(a.len(), b.len());
    debug_assert_eq!(a.len(), c.len());
    debug_assert_eq!(a.len(), result.len());

    let len = a.len();
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vle32.v v1, ({b})",
            "vle32.v v2, ({c})",
            "vfmacc.vv v2, v0, v1",
            "vse32.v v2, ({r})",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            b = in(reg) b.as_ptr().add(done),
            c = in(reg) c.as_ptr().add(done),
            r = in(reg) result.as_mut_ptr().add(done),
            out("v0") _,
            out("v1") _,
            out("v2") _,
            options(nostack),
        );
        done += vl;
    }
}

/// RVV-optimized scalar multiply: result = a * scalar
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. All slices must have equal length.
#[cfg(target_arch = "riscv64")]
pub unsafe fn scale_rvv(a: &[f32], scalar: f32, result: &mut [f32]) {
    debug_assert_eq!(a.len(), result.len());

    let len = a.len();
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vfmul.vf v0, v0, {s}",
            "vse32.v v0, ({r})",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            s = in(freg) scalar,
            r = in(reg) result.as_mut_ptr().add(done),
            out("v0") _,
            options(nostack),
        );
        done += vl;
    }
}

/// RVV-optimized sum reduction
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension.
#[cfg(target_arch = "riscv64")]
pub unsafe fn sum_rvv(a: &[f32]) -> f32 {
    let len = a.len();
    let mut acc = 0.0f32;
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vfmv.s.f v1, {acc}",
            "vfredusum.vs v1, v0, v1",
            "vfmv.f.s {acc}, v1",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            acc = inout(freg) acc,
            out("v0") _,
            out("v1") _,
            options(nostack, readonly),
        );
        done += vl;
    }
    acc
}

/// RVV-optimized max reduction
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. Array must be non-empty.
#[cfg(target_arch = "riscv64")]
pub unsafe fn max_rvv(a: &[f32]) -> f32 {
    debug_assert!(!a.is_empty());

    let len = a.len();
    let mut acc = f32::NEG_INFINITY;
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vfmv.s.f v1, {acc}",
            "vfredmax.vs v1, v0, v1",
            "vfmv.f.s {acc}, v1",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            acc = inout(freg) acc,
            out("v0") _,
            out("v1") _,
            options(nostack, readonly),
        );
        done += vl;
    }
    acc
}

/// RVV-optimized min reduction
///
/// # Safety
///
/// Requires a RISC-V 64-bit hart with the V extension. Array must be non-empty.
#[cfg(target_arch = "riscv64")]
pub unsafe fn min_rvv(a: &[f32]) -> f32 {
    debug_assert!(!a.is_empty());

    let len = a.len();
    let mut acc = f32::INFINITY;
    let mut done = 0;
    while done < len {
        let vl: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vfmv.s.f v1, {acc}",
            "vfredmin.vs v1, v0, v1",
            "vfmv.f.s {acc}, v1",
            ".option pop",
            vl = out(reg) vl,
            n = in(reg) len - done,
            a = in(reg) a.as_ptr().add(done),
            acc = inout(freg) acc,
            out("v0") _,
            out("v1") _,
            options(nostack, readonly),
        );
        done += vl;
    }
    acc
}

// ============================================================================
// Scalar fallbacks for non-RISC-V platforms
// ============================================================================

#[cfg(not(target_arch = "riscv64"))]
pub fn dot_rvv(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

#[cfg(not(target_arch = "riscv64"))]
pub fn add_rvv(a: &[f32], b: &[f32], result: &mut [f32]) {
    for i in 0..a.len() {
        result[i] = a[i] + b[i];
    }
}

#[cfg(not(target_arch = "riscv64"))]
pub fn mul_rvv(a: &[f32], b: &[f32], result: &mut [f32]) {
    for i in 0..a.len() {
        result[i] = a[i] * b[i];
    }
}

#[cfg(not(target_arch = "riscv64"))]
pub fn matvec_rvv(matrix: &[f32], vector: &[f32], result: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows {
        let mut sum = 0.0;
        for j in 0..cols {
            sum += matrix[i * cols + j] * vector[j];
        }
        result[i] = sum;
    }
}

#[cfg(not(target_arch = "riscv64"))]
pub fn fma_rvv(a: &[f32], b: &[f32], c: &[f32], result: &mut [f32]) {
    for i in 0..a.len() {
        result[i] = a[i] * b[i] + c[i];
    }
}

#[cfg(not(target_arch = "riscv64"))]
pub fn scale_rvv(a: &[f32], scalar: f32, result: &mut [f32]) {
    for i in 0..a.len() {
        result[i] = a[i] * scalar;
    }
}

#[cfg(not(target_arch = "riscv64"))]
pub fn sum_rvv(a: &[f32]) -> f32 {
    a.iter().sum()
}

#[cfg(not(target_arch = "riscv64"))]
pub fn max_rvv(a: &[f32]) -> f32 {
    a.iter().cloned().fold(f32::NEG_INFINITY, f32::max)
}

#[cfg(not(target_arch = "riscv64"))]
pub fn min_rvv(a: &[f32]) -> f32 {
    a.iter().cloned().fold(f32::INFINITY, f32::min)
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    #[test]
    fn test_rvv_dot() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let b = std::vec![2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { dot_rvv(&a, &b) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = dot_rvv(&a, &b);

        // 1*2 + 2*3 + 3*4 + 4*5 + 5*6 + 6*7 + 7*8 + 8*9 = 240
        assert_eq!(result, 240.0);
    }

    #[test]
    fn test_rvv_dot_odd_length() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let b = std::vec![2.0, 3.0, 4.0, 5.0, 6.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { dot_rvv(&a, &b) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = dot_rvv(&a, &b);

        // 1*2 + 2*3 + 3*4 + 4*5 + 5*6 = 70
        assert_eq!(result, 70.0);
    }

    #[test]
    fn test_rvv_add() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];
        let b = std::vec![10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0];
        let mut result = std::vec![0.0; 9];

        #[cfg(target_arch = "riscv64")]
        unsafe {
            add_rvv(&a, &b, &mut result)
        };

        #[cfg(not(target_arch = "riscv64"))]
        add_rvv(&a, &b, &mut result);

        assert_eq!(
            result,
            std::vec![11.0, 22.0, 33.0, 44.0, 55.0, 66.0, 77.0, 88.0, 99.0]
        );
    }

    #[test]
    fn test_rvv_mul() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0];
        let b = std::vec![2.0, 3.0, 4.0, 5.0];
        let mut result = std::vec![0.0; 4];

        #[cfg(target_arch = "riscv64")]
        unsafe {
            mul_rvv(&a, &b, &mut result)
        };

        #[cfg(not(target_arch = "riscv64"))]
        mul_rvv(&a, &b, &mut result);

        assert_eq!(result, std::vec![2.0, 6.0, 12.0, 20.0]);
    }

    #[test]
    fn test_rvv_matvec() {
        // 2x4 matrix
        let matrix = std::vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let vector = std::vec![1.0, 1.0, 1.0, 1.0];
        let mut result = std::vec![0.0; 2];

        #[cfg(target_arch = "riscv64")]
        unsafe {
            matvec_rvv(&matrix, &vector, &mut result, 2, 4)
        };

        #[cfg(not(target_arch = "riscv64"))]
        matvec_rvv(&matrix, &vector, &mut result, 2, 4);

        // Row 0: 1+2+3+4 = 10
        // Row 1: 5+6+7+8 = 26
        assert_eq!(result, std::vec![10.0, 26.0]);
    }

    #[test]
    fn test_rvv_fma() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0];
        let b = std::vec![2.0, 2.0, 2.0, 2.0];
        let c = std::vec![10.0, 20.0, 30.0, 40.0];
        let mut result = std::vec![0.0; 4];

        #[cfg(target_arch = "riscv64")]
        unsafe {
            fma_rvv(&a, &b, &c, &mut result)
        };

        #[cfg(not(target_arch = "riscv64"))]
        fma_rvv(&a, &b, &c, &mut result);

        // a*b+c = [1*2+10, 2*2+20, 3*2+30, 4*2+40] = [12, 24, 36, 48]
        assert_eq!(result, std::vec![12.0, 24.0, 36.0, 48.0]);
    }

    #[test]
    fn test_rvv_scale() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let mut result = std::vec![0.0; 5];

        #[cfg(target_arch = "riscv64")]
        unsafe {
            scale_rvv(&a, 3.0, &mut result)
        };

        #[cfg(not(target_arch = "riscv64"))]
        scale_rvv(&a, 3.0, &mut result);

        assert_eq!(result, std::vec![3.0, 6.0, 9.0, 12.0, 15.0]);
    }

    #[test]
    fn test_rvv_sum() {
        let a = std::vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { sum_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = sum_rvv(&a);

        assert_eq!(result, 55.0);
    }

    #[test]
    fn test_rvv_max() {
        let a = std::vec![1.0, 5.0, 3.0, 9.0, 2.0, 7.0, 4.0, 8.0, 6.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { max_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = max_rvv(&a);

        assert_eq!(result, 9.0);
    }

    #[test]
    fn test_rvv_min() {
        let a = std::vec![5.0, 3.0, 9.0, 1.0, 7.0, 4.0, 8.0, 6.0, 2.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { min_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = min_rvv(&a);

        assert_eq!(result, 1.0);
    }

    #[test]
    fn test_rvv_max_with_negative() {
        let a = std::vec![-5.0, -3.0, -9.0, -1.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { max_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = max_rvv(&a);

        assert_eq!(result, -1.0);
    }

    #[test]
    fn test_rvv_min_with_negative() {
        let a = std::vec![-5.0, -3.0, -9.0, -1.0];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { min_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = min_rvv(&a);

        assert_eq!(result, -9.0);
    }

    #[test]
    fn test_rvv_empty_array_sum() {
        let a: std::vec::Vec<f32> = std::vec![];

        #[cfg(target_arch = "riscv64")]
        let result = unsafe { sum_rvv(&a) };

        #[cfg(not(target_arch = "riscv64"))]
        let result = sum_rvv(&a);

        assert_eq!(result, 0.0);
    }

    /// Fill every vector register with NaN-free garbage so that a kernel reading a
    /// register it never wrote produces a visibly wrong answer.
    #[cfg(target_arch = "riscv64")]
    unsafe fn poison_vector_registers() {
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            "vsetvli {t}, zero, e32, m8, ta, ma",
            "vfmv.v.f v0, {x}",
            "vfmv.v.f v8, {x}",
            "vfmv.v.f v16, {x}",
            "vfmv.v.f v24, {x}",
            ".option pop",
            t = out(reg) _,
            x = in(freg) 1.0e6f32,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            out("v4") _, out("v5") _, out("v6") _, out("v7") _,
            out("v8") _, out("v9") _, out("v10") _, out("v11") _,
            out("v12") _, out("v13") _, out("v14") _, out("v15") _,
            out("v16") _, out("v17") _, out("v18") _, out("v19") _,
            out("v20") _, out("v21") _, out("v22") _, out("v23") _,
            out("v24") _, out("v25") _, out("v26") _, out("v27") _,
            out("v28") _, out("v29") _, out("v30") _, out("v31") _,
            options(nomem, nostack),
        );
    }

    #[cfg(not(target_arch = "riscv64"))]
    unsafe fn poison_vector_registers() {}

    /// Compare every kernel with plain scalar arithmetic for all lengths around
    /// common vector sizes. Inputs are small integers, so f32 results are exact.
    #[test]
    #[allow(unused_unsafe)]
    fn test_rvv_matches_scalar_for_all_lengths() {
        for n in 1..=130usize {
            let a: std::vec::Vec<f32> = (0..n).map(|i| (i % 7) as f32 - 3.0).collect();
            let b: std::vec::Vec<f32> = (0..n).map(|i| (i % 5) as f32 + 1.0).collect();
            let c: std::vec::Vec<f32> = (0..n).map(|i| (i % 11) as f32).collect();
            // All negative / all positive: a stray zero would win the comparison.
            let neg: std::vec::Vec<f32> = c.iter().map(|x| x - 20.0).collect();
            let pos: std::vec::Vec<f32> = c.iter().map(|x| x + 20.0).collect();

            let dot: f32 = (0..n).map(|i| a[i] * b[i]).sum();
            let dot_cb: f32 = (0..n).map(|i| c[i] * b[i]).sum();
            let sum: f32 = a.iter().sum();
            let max = neg.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let min = pos.iter().copied().fold(f32::INFINITY, f32::min);

            let mut out = std::vec![0.0f32; n];
            unsafe {
                poison_vector_registers();
                assert_eq!(dot_rvv(&a, &b), dot, "dot n={n}");
                poison_vector_registers();
                assert_eq!(sum_rvv(&a), sum, "sum n={n}");
                poison_vector_registers();
                assert_eq!(max_rvv(&neg), max, "max n={n}");
                poison_vector_registers();
                assert_eq!(min_rvv(&pos), min, "min n={n}");

                let matrix = [a.as_slice(), c.as_slice()].concat();
                let mut rows = [0.0f32; 2];
                poison_vector_registers();
                matvec_rvv(&matrix, &b, &mut rows, 2, n);
                assert_eq!(rows, [dot, dot_cb], "matvec n={n}");

                add_rvv(&a, &b, &mut out);
                assert!((0..n).all(|i| out[i] == a[i] + b[i]), "add n={n}");
                mul_rvv(&a, &b, &mut out);
                assert!((0..n).all(|i| out[i] == a[i] * b[i]), "mul n={n}");
                fma_rvv(&a, &b, &c, &mut out);
                assert!((0..n).all(|i| out[i] == a[i] * b[i] + c[i]), "fma n={n}");
                scale_rvv(&a, 3.0, &mut out);
                assert!((0..n).all(|i| out[i] == a[i] * 3.0), "scale n={n}");
            }
        }
    }
}
