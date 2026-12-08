//! Compile-time-selected leaf kernels for the Gf128 additive NTT.
//!
//! Transform scheduling and cache-blocking policy stay in the parent module;
//! this module owns the architecture-specific operations on blocks of data.

use crate::field::Gf128;

mod portable;

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
mod aarch64;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
    target_feature = "vpclmulqdq"
))]
mod x86_64;

#[inline]
pub(super) fn butterfly_row_pair(top: &mut [Gf128], bot: &mut [Gf128], twiddle: Gf128) {
    debug_assert_eq!(top.len(), bot.len());

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
        target_feature = "vpclmulqdq"
    ))]
    // SAFETY: the cfg gate guarantees the required target features.
    unsafe {
        x86_64::butterfly_row_pair(top, bot, twiddle);
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe {
        aarch64::butterfly_row_pair(top, bot, twiddle);
    }

    #[cfg(not(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "pclmulqdq",
            target_feature = "sse4.1",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    )))]
    portable::butterfly_row_pair(top, bot, twiddle);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn butterfly_fused_2layer(
    a: &mut [Gf128],
    b: &mut [Gf128],
    c: &mut [Gf128],
    d: &mut [Gf128],
    t_outer: Gf128,
    t_inner_a: Gf128,
    t_inner_b: Gf128,
) {
    debug_assert_eq!(a.len(), b.len());
    debug_assert_eq!(a.len(), c.len());
    debug_assert_eq!(a.len(), d.len());

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
        target_feature = "vpclmulqdq"
    ))]
    // SAFETY: the cfg gate guarantees the required target features.
    unsafe {
        x86_64::butterfly_fused_2layer(a, b, c, d, t_outer, t_inner_a, t_inner_b);
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe {
        aarch64::butterfly_fused_2layer(a, b, c, d, t_outer, t_inner_a, t_inner_b);
    }

    #[cfg(not(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "pclmulqdq",
            target_feature = "sse4.1",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    )))]
    portable::butterfly_fused_2layer(a, b, c, d, t_outer, t_inner_a, t_inner_b);
}

/// Butterfly rows `(top, bot)` lane by lane with a half-width twiddle
/// (`twiddle.hi == 0`, all twiddles of the deepest layers): `u' = u + t·v`,
/// `v' = v + u'`.
#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
#[inline]
pub(super) fn butterfly_rows_half_width(top: &mut [Gf128], bot: &mut [Gf128], t_lo: u64) {
    debug_assert_eq!(top.len(), bot.len());
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe { aarch64::butterfly_rows_half_width(top, bot, t_lo) }
}

/// Process one fused-four-layer row group across every interleaved NTT lane.
///
/// # Safety
/// The caller must ensure the 16 row slices selected by `r` are valid and
/// disjoint from any row group being processed concurrently.
#[inline]
pub(super) unsafe fn butterfly_fused_4layer_row(
    ptr: *mut Gf128,
    sixteenth: usize,
    num_ntts: usize,
    r: usize,
    twiddles: &[Gf128; 15],
) {
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
        target_feature = "vpclmulqdq"
    ))]
    // SAFETY: target features are guaranteed by cfg; the caller owns the row
    // geometry and disjointness contract.
    unsafe {
        x86_64::butterfly_fused_4layer_row(ptr, sixteenth, num_ntts, r, twiddles);
    }

    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
        target_feature = "vpclmulqdq"
    )))]
    // SAFETY: forwarded caller contract.
    unsafe {
        portable::butterfly_fused_4layer_row(ptr, sixteenth, num_ntts, r, twiddles);
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
#[inline]
pub(super) unsafe fn butterfly_neon_block(chunk: &mut [Gf128], twiddle: Gf128, half: usize) {
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe { aarch64::butterfly_block(chunk, twiddle, half) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
#[inline]
pub(super) unsafe fn butterfly_neon_block_pair(
    data: &mut [Gf128],
    base: usize,
    t_a: Gf128,
    t_b: Gf128,
) {
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe { aarch64::butterfly_block_pair(&mut data[base..base + 4], t_a, t_b) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
#[inline]
pub(super) unsafe fn butterfly_neon_block_pair_chunk(chunk: &mut [Gf128], t_a: Gf128, t_b: Gf128) {
    // SAFETY: the cfg gate guarantees PMULL through the aes feature.
    unsafe { aarch64::butterfly_block_pair(chunk, t_a, t_b) }
}

#[cfg(all(test, target_arch = "aarch64", target_feature = "aes"))]
mod tests {
    use super::{aarch64, portable};
    use crate::field::Gf128;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn elems(&mut self, n: usize) -> Vec<Gf128> {
            (0..n).map(|_| Gf128::new(self.next(), self.next())).collect()
        }
    }

    /// The NEON butterflies equal their portable twins value for value: the
    /// row pair and the fused two layers for zero, half-width and general
    /// twiddles, and the half-width rows, at lengths with and without a
    /// tail.
    #[test]
    fn neon_butterflies_match_portable() {
        let mut rng = Rng(0x5EED);
        for len in [1usize, 2, 3, 8, 16, 37] {
            let twiddles = [
                Gf128::ZERO,
                Gf128::new(rng.next(), 0),
                Gf128::new(rng.next(), rng.next()),
                Gf128::new(u64::MAX, u64::MAX),
            ];
            for &t in &twiddles {
                let (top, bot) = (rng.elems(len), rng.elems(len));
                let (mut pt, mut pb) = (top.clone(), bot.clone());
                let (mut nt, mut nb) = (top.clone(), bot.clone());
                portable::butterfly_row_pair(&mut pt, &mut pb, t);
                // SAFETY: the cfg gate guarantees PMULL.
                unsafe { aarch64::butterfly_row_pair(&mut nt, &mut nb, t) };
                assert!(pt == nt && pb == nb, "row pair len={len} t={t:?}");
                if t.hi == 0 {
                    let (mut ht, mut hb) = (top.clone(), bot.clone());
                    // SAFETY: as above.
                    unsafe { aarch64::butterfly_rows_half_width(&mut ht, &mut hb, t.lo) };
                    assert!(pt == ht && pb == hb, "half width len={len} t={t:?}");
                }
                for &t_inner_a in &twiddles {
                    let t_inner_b = Gf128::new(rng.next(), rng.next());
                    let rows: Vec<Vec<Gf128>> = (0..4).map(|_| rng.elems(len)).collect();
                    let mut p = rows.clone();
                    let mut n = rows.clone();
                    let [pa, pb, pc, pd] = &mut p[..] else { unreachable!() };
                    portable::butterfly_fused_2layer(pa, pb, pc, pd, t, t_inner_a, t_inner_b);
                    let [na, nb, nc, nd] = &mut n[..] else { unreachable!() };
                    // SAFETY: as above.
                    unsafe {
                        aarch64::butterfly_fused_2layer(na, nb, nc, nd, t, t_inner_a, t_inner_b)
                    };
                    assert!(p == n, "fused len={len} t={t:?} t_inner_a={t_inner_a:?}");
                }
            }
        }
    }
}
