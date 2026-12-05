use crate::field::Gf128;
use core::arch::aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64, vst1q_u64};
use field::gf128::neon::{fold_x64, ld, mul_fixed_wide, pmull_hi, pmull_lo, prep_fixed};

/// Store a vector into one field element.
///
/// # Safety
/// Requires NEON (always present with the `aes` feature).
#[inline(always)]
unsafe fn st(x: &mut Gf128, v: uint64x2_t) {
    // SAFETY: `Gf128` is `repr(C, align(16))` with `lo` then `hi`, so its
    // address is a valid, aligned 16-byte word pair. The pointer is taken
    // from the whole element, so it covers all 16 bytes that the store writes.
    unsafe { vst1q_u64((x as *mut Gf128).cast::<u64>(), v) }
}

/// `x · t` for a twiddle prepared by `prep_fixed` into `(rl, rh)`: four
/// PMULLs to the 191-bit product and one to fold it, against six for the
/// general product, with the value in vector registers throughout. The
/// result is the same reduced field element.
///
/// # Safety
/// Requires the `aes` target feature.
#[inline(always)]
unsafe fn mul_prepared(x: uint64x2_t, rl: uint64x2_t, rh: uint64x2_t) -> uint64x2_t {
    // SAFETY: caller guarantees PMULL.
    unsafe {
        let (t0, t1) = mul_fixed_wide(x, rl, rh);
        fold_x64(t0, t1, vdupq_n_u64(0x87), vdupq_n_u64(0))
    }
}

/// The twin of `portable::butterfly_row_pair` with the twiddle prepared once
/// for [`mul_prepared`].
///
/// # Safety
/// Requires the `aes` target feature.
#[target_feature(enable = "aes")]
pub(super) unsafe fn butterfly_row_pair(top: &mut [Gf128], bot: &mut [Gf128], twiddle: Gf128) {
    // SAFETY: caller guarantees the aes target feature.
    unsafe {
        let (rl, rh) = prep_fixed(&twiddle);
        for (u_ref, v_ref) in top.iter_mut().zip(bot.iter_mut()) {
            let v = ld(v_ref);
            let new_u = veorq_u64(ld(u_ref), mul_prepared(v, rl, rh));
            st(u_ref, new_u);
            st(v_ref, veorq_u64(v, new_u));
        }
    }
}

/// The twin of `portable::butterfly_fused_2layer` with the three twiddles
/// prepared once for [`mul_prepared`].
///
/// # Safety
/// Requires the `aes` target feature.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "aes")]
pub(super) unsafe fn butterfly_fused_2layer(
    a: &mut [Gf128],
    b: &mut [Gf128],
    c: &mut [Gf128],
    d: &mut [Gf128],
    t_outer: Gf128,
    t_inner_a: Gf128,
    t_inner_b: Gf128,
) {
    // SAFETY: caller guarantees the aes target feature.
    unsafe {
        let (ol, oh) = prep_fixed(&t_outer);
        let (al, ah) = prep_fixed(&t_inner_a);
        let (bl, bh) = prep_fixed(&t_inner_b);
        let rows = a
            .iter_mut()
            .zip(b.iter_mut())
            .zip(c.iter_mut())
            .zip(d.iter_mut());
        for (((a_ref, b_ref), c_ref), d_ref) in rows {
            let xc = ld(c_ref);
            let xd = ld(d_ref);
            // Layer L: (a, c) and (b, d) with the outer twiddle.
            let na = veorq_u64(ld(a_ref), mul_prepared(xc, ol, oh));
            let xc = veorq_u64(xc, na);
            let nb = veorq_u64(ld(b_ref), mul_prepared(xd, ol, oh));
            let xd = veorq_u64(xd, nb);
            // Layer L+1: (a, b) and (c, d) with the inner twiddles.
            let na2 = veorq_u64(na, mul_prepared(nb, al, ah));
            let nc2 = veorq_u64(xc, mul_prepared(xd, bl, bh));
            st(a_ref, na2);
            st(b_ref, veorq_u64(nb, na2));
            st(c_ref, nc2);
            st(d_ref, veorq_u64(xd, nc2));
        }
    }
}

/// Rows `(top, bot)` with a half-width twiddle `t_lo`: `v · t_lo` is the
/// 191-bit value `v.lo·t + X^64·(v.hi·t)`, two PMULLs, folded by one more,
/// the product of `mul_polynomial_u64` without its moves through general
/// registers.
///
/// # Safety
/// Requires the `aes` target feature.
#[target_feature(enable = "aes")]
pub(super) unsafe fn butterfly_rows_half_width(top: &mut [Gf128], bot: &mut [Gf128], t_lo: u64) {
    // SAFETY: caller guarantees the aes target feature.
    unsafe {
        let t = vdupq_n_u64(t_lo);
        let g = vdupq_n_u64(0x87);
        let z = vdupq_n_u64(0);
        for (u_ref, v_ref) in top.iter_mut().zip(bot.iter_mut()) {
            let v = ld(v_ref);
            let product = fold_x64(pmull_lo(v, t), pmull_hi(v, t), g, z);
            let new_u = veorq_u64(ld(u_ref), product);
            st(u_ref, new_u);
            st(v_ref, veorq_u64(v, new_u));
        }
    }
}

/// Process two butterflies at a time within a block sharing one twiddle.
///
/// # Safety
/// Requires the `aes` target feature.
#[target_feature(enable = "aes")]
pub(super) unsafe fn butterfly_block(chunk: &mut [Gf128], twiddle: Gf128, half: usize) {
    use crate::field::gf128_kernels::aarch64::ghash_mul_vec2_neon;

    debug_assert!(half >= 2);
    debug_assert_eq!(chunk.len(), 2 * half);
    let mut idx0 = 0;
    while idx0 < half {
        let idx1 = idx0 + half;
        let u_a = chunk[idx0];
        let v_a = chunk[idx1];
        let u_b = chunk[idx0 + 1];
        let v_b = chunk[idx1 + 1];

        // SAFETY: caller guarantees the aes target feature.
        let product = unsafe { ghash_mul_vec2_neon([twiddle, twiddle], [v_a, v_b]) };
        let new_u_a = Gf128 {
            lo: u_a.lo ^ product[0].lo,
            hi: u_a.hi ^ product[0].hi,
        };
        let new_u_b = Gf128 {
            lo: u_b.lo ^ product[1].lo,
            hi: u_b.hi ^ product[1].hi,
        };
        let new_v_a = Gf128 {
            lo: v_a.lo ^ new_u_a.lo,
            hi: v_a.hi ^ new_u_a.hi,
        };
        let new_v_b = Gf128 {
            lo: v_b.lo ^ new_u_b.lo,
            hi: v_b.hi ^ new_u_b.hi,
        };

        chunk[idx0] = new_u_a;
        chunk[idx1] = new_v_a;
        chunk[idx0 + 1] = new_u_b;
        chunk[idx1 + 1] = new_v_b;
        idx0 += 2;
    }
}

/// Process the single pair in each of two adjacent blocks with distinct
/// twiddles.
///
/// # Safety
/// Requires the `aes` target feature.
#[target_feature(enable = "aes")]
pub(super) unsafe fn butterfly_block_pair(chunk: &mut [Gf128], t_a: Gf128, t_b: Gf128) {
    use crate::field::gf128_kernels::aarch64::ghash_mul_vec2_neon;

    debug_assert_eq!(chunk.len(), 4);
    let u_a = chunk[0];
    let v_a = chunk[1];
    let u_b = chunk[2];
    let v_b = chunk[3];

    // SAFETY: caller guarantees the aes target feature.
    let product = unsafe { ghash_mul_vec2_neon([t_a, t_b], [v_a, v_b]) };
    let new_u_a = Gf128 {
        lo: u_a.lo ^ product[0].lo,
        hi: u_a.hi ^ product[0].hi,
    };
    let new_u_b = Gf128 {
        lo: u_b.lo ^ product[1].lo,
        hi: u_b.hi ^ product[1].hi,
    };
    let new_v_a = Gf128 {
        lo: v_a.lo ^ new_u_a.lo,
        hi: v_a.hi ^ new_u_a.hi,
    };
    let new_v_b = Gf128 {
        lo: v_b.lo ^ new_u_b.lo,
        hi: v_b.hi ^ new_u_b.hi,
    };

    chunk[0] = new_u_a;
    chunk[1] = new_v_a;
    chunk[2] = new_u_b;
    chunk[3] = new_v_b;
}
