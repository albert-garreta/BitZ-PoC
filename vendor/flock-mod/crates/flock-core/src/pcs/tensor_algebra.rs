// Copyright 2025 The Binius Developers
// Copyright 2025 Irreducible, Inc.
// Modifications copyright 2026 Succinct Labs, Benedikt Bunz, William Wang
// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// Ported from binius64's `crates/math/src/tensor_algebra.rs`
// (https://github.com/binius-zk/binius64), specialized to `F = F_2`,
// `FE = F_{2^128}`.

//! Tensor algebra over `F_{2^128} ⊗_{F_2} F_{2^128}`.
//!
//! An element is a length-128 vector of `Gf128` (the "vertical-subring" elements
//! in DP24 nomenclature). Conceptually it's a 128×128 F_2 matrix, where row `i`
//! is `elems[i]` viewed via its bit-decomposition in the GHASH polynomial
//! basis (`bit_j(elems[i])` = coefficient of `γ^i ⊗ γ^j` in the tensor algebra).
//!
//! Used by the verifier's polylog `eval_rs_eq` (DP24 §1.3, Figure 3).

use crate::field::{Gf128, Gf128Product};
use core::ops::{Add, AddAssign};

/// The degree of `F_{2^128}` over `F_2`.
pub const DEGREE: usize = 128;

/// An element of `F_{2^128} ⊗_{F_2} F_{2^128}`, stored inline as 128 `Gf128`
/// elements (2 KiB on the stack, zero heap allocations).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TensorAlgebra {
    /// Length-128 array. `elems[i]` is the coefficient of `γ^i` in the
    /// vertical basis decomposition.
    pub elems: [Gf128; DEGREE],
}

impl TensorAlgebra {
    /// All-zero element.
    pub fn zero() -> Self {
        Self {
            elems: [Gf128::ZERO; DEGREE],
        }
    }

    /// Multiplicative identity: `1 ⊗ 1`.
    pub fn one() -> Self {
        let mut elems = [Gf128::ZERO; DEGREE];
        elems[0] = Gf128::ONE;
        Self { elems }
    }

    /// Embed `x ∈ F_{2^128}` into the vertical subring: returns `1 ⊗ x`.
    pub fn from_vertical(x: Gf128) -> Self {
        let mut elems = [Gf128::ZERO; DEGREE];
        elems[0] = x;
        Self { elems }
    }

    /// Multiply by an element of the vertical subring: each `elems[i]` is
    /// scaled by `scalar` in `F_{2^128}`.
    pub fn scale_vertical(mut self, scalar: Gf128) -> Self {
        for e in self.elems.iter_mut() {
            *e *= scalar;
        }
        self
    }

    /// Multiply by an element of the horizontal subring. Implemented as
    /// `transpose ∘ scale_vertical ∘ transpose`.
    pub fn scale_horizontal(self, scalar: Gf128) -> Self {
        self.transpose().scale_vertical(scalar).transpose()
    }

    /// Transpose the tensor algebra element: swap vertical and horizontal
    /// subring roles. Concretely, after transpose, `bit_j(elems'[i]) =
    /// bit_i(elems[j])` for all `i, j ∈ [0, 128)`.
    pub fn transpose(mut self) -> Self {
        square_transpose(&mut self.elems);
        self
    }

    /// Fold the tensor algebra element to a single `Gf128` by scaling rows with
    /// `coeffs` (length 128) and summing with deferred reduction.
    ///
    /// Computes `Σ_i coeffs[i] · transpose(self).elems[i]`.
    pub fn fold_vertical(self, coeffs: &[Gf128]) -> Gf128 {
        assert_eq!(
            coeffs.len(),
            DEGREE,
            "fold_vertical: coeffs.len() must be 128"
        );
        let transposed = self.transpose();
        let mut acc = Gf128Product::zero();
        for (&e, &c) in transposed.elems.iter().zip(coeffs.iter()) {
            acc ^= e.mul_unreduced(c);
        }
        acc.reduce()
    }
}

impl Add<&TensorAlgebra> for TensorAlgebra {
    type Output = TensorAlgebra;
    fn add(mut self, rhs: &TensorAlgebra) -> TensorAlgebra {
        self += rhs;
        self
    }
}

impl AddAssign<&TensorAlgebra> for TensorAlgebra {
    fn add_assign(&mut self, rhs: &TensorAlgebra) {
        for (a, b) in self.elems.iter_mut().zip(rhs.elems.iter()) {
            *a = *a + *b;
        }
    }
}

/// In-place 128×128 F_2 matrix transpose of the Gf128 coefficient table.
///
/// On input: `elems[i]` viewed as a 128-bit row; bit `j` is the F_2 coefficient
/// at position `(i, j)`.
/// On output: bit `j` of `elems[i]` becomes the old bit `i` of `elems[j]`.
///
/// Transposing exchanges the row index with the column index. This exchanges
/// them one index bit at a time: for the bit of weight `w`, the entries with
/// that bit clear in the row and set in the column trade places with the
/// entries `w` rows down and `w` columns back. The seven exchanges act on
/// different index bits, so together they are the transpose. For `w = 64` the
/// trade is whole words; below, it is a masked shift inside each word. About
/// 450 row-pair steps, against one read per bit (16,384) in the scan this
/// replaces.
pub(crate) fn square_transpose(elems: &mut [Gf128]) {
    assert_eq!(
        elems.len(),
        DEGREE,
        "square_transpose: input must be length 128"
    );

    let (upper, lower) = elems.split_at_mut(DEGREE / 2);
    for (a, b) in upper.iter_mut().zip(lower.iter_mut()) {
        core::mem::swap(&mut a.hi, &mut b.lo);
    }
    // (w, the positions of a word whose index has the bit of weight w clear)
    const EXCHANGES: [(usize, u64); 6] = [
        (32, 0x0000_0000_FFFF_FFFF),
        (16, 0x0000_FFFF_0000_FFFF),
        (8, 0x00FF_00FF_00FF_00FF),
        (4, 0x0F0F_0F0F_0F0F_0F0F),
        (2, 0x3333_3333_3333_3333),
        (1, 0x5555_5555_5555_5555),
    ];
    for (w, clear) in EXCHANGES {
        for rows in elems.chunks_exact_mut(2 * w) {
            let (upper, lower) = rows.split_at_mut(w);
            for (a, b) in upper.iter_mut().zip(lower.iter_mut()) {
                let lo = ((a.lo >> w) ^ b.lo) & clear;
                a.lo ^= lo << w;
                b.lo ^= lo;
                let hi = ((a.hi >> w) ^ b.hi) & clear;
                a.hi ^= hi << w;
                b.hi ^= hi;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed)
        }
        fn nx(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^ (z >> 31)
        }
        fn f128(&mut self) -> Gf128 {
            Gf128 {
                lo: self.nx(),
                hi: self.nx(),
            }
        }
        fn ta(&mut self) -> TensorAlgebra {
            let elems = core::array::from_fn(|_| self.f128());
            TensorAlgebra { elems }
        }
    }

    #[test]
    fn transpose_involution() {
        let mut rng = Rng::new(0xC0FFEE);
        for _ in 0..10 {
            let t = rng.ta();
            assert_eq!(t.clone().transpose().transpose(), t);
        }
    }

    /// The bit-by-bit transpose `square_transpose` replaced: every output
    /// bit read from its one input bit.
    fn transpose_by_scan(elems: &[Gf128]) -> Vec<Gf128> {
        let bit = |x: Gf128, b: usize| -> u64 {
            if b < 64 {
                (x.lo >> b) & 1
            } else {
                (x.hi >> (b - 64)) & 1
            }
        };
        (0..DEGREE)
            .map(|i| {
                let mut out = Gf128::ZERO;
                for j in 0..DEGREE {
                    if j < 64 {
                        out.lo |= bit(elems[j], i) << j;
                    } else {
                        out.hi |= bit(elems[j], i) << (j - 64);
                    }
                }
                out
            })
            .collect()
    }

    #[test]
    fn transpose_matches_the_bit_scan() {
        let mut rng = Rng::new(0x7A25);
        // Random matrices, and every single-bit matrix of one row and of one
        // column (each exchange step moves some of them and leaves others).
        let mut cases: Vec<TensorAlgebra> = (0..20).map(|_| rng.ta()).collect();
        for k in 0..DEGREE {
            let one_bit = |b: usize| {
                if b < 64 {
                    Gf128 { lo: 1 << b, hi: 0 }
                } else {
                    Gf128 { lo: 0, hi: 1 << (b - 64) }
                }
            };
            let mut row = TensorAlgebra::zero();
            row.elems[37] = one_bit(k);
            cases.push(row);
            let mut column = TensorAlgebra::zero();
            column.elems[k] = one_bit(101);
            cases.push(column);
        }
        for t in cases {
            let expected = transpose_by_scan(&t.elems);
            assert_eq!(t.transpose().elems.as_slice(), expected.as_slice());
        }
    }

    #[test]
    fn transpose_bit_semantics() {
        // bit_j(elems[i]) on input becomes bit_i(elems[j]) on output.
        let mut rng = Rng::new(42);
        let original = rng.ta();
        let transposed = original.clone().transpose();

        fn bit(x: Gf128, b: usize) -> u64 {
            if b < 64 {
                (x.lo >> b) & 1
            } else {
                (x.hi >> (b - 64)) & 1
            }
        }

        for i in 0..DEGREE {
            for j in 0..DEGREE {
                let orig_ij = bit(original.elems[i], j);
                let trans_ji = bit(transposed.elems[j], i);
                assert_eq!(orig_ij, trans_ji, "transpose mismatch at (i={i}, j={j})");
            }
        }
    }

    #[test]
    fn from_vertical_scale_vertical() {
        // from_vertical(x).scale_vertical(y) should equal from_vertical(x*y).
        let mut rng = Rng::new(123);
        for _ in 0..10 {
            let x = rng.f128();
            let y = rng.f128();
            let lhs = TensorAlgebra::from_vertical(x).scale_vertical(y);
            let rhs = TensorAlgebra::from_vertical(x * y);
            assert_eq!(lhs, rhs);
        }
    }

    #[test]
    fn scale_horizontal_via_transpose() {
        // scale_horizontal(s) == transpose.scale_vertical(s).transpose by
        // construction, but verify the API works end-to-end.
        let mut rng = Rng::new(456);
        for _ in 0..10 {
            let t = rng.ta();
            let s = rng.f128();
            let via_api = t.clone().scale_horizontal(s);
            let manual = t.transpose().scale_vertical(s).transpose();
            assert_eq!(via_api, manual);
        }
    }

    #[test]
    fn add_is_xor_pairwise() {
        let mut rng = Rng::new(789);
        let a = rng.ta();
        let b = rng.ta();
        let sum = a.clone() + &b;
        for i in 0..DEGREE {
            let expected = Gf128 {
                lo: a.elems[i].lo ^ b.elems[i].lo,
                hi: a.elems[i].hi ^ b.elems[i].hi,
            };
            assert_eq!(sum.elems[i], expected);
        }
    }

    #[test]
    fn add_zero_is_identity() {
        let mut rng = Rng::new(1011);
        let t = rng.ta();
        let z = TensorAlgebra::zero();
        assert_eq!(t.clone() + &z, t);
    }

    #[test]
    fn one_from_vertical_one() {
        assert_eq!(
            TensorAlgebra::one(),
            TensorAlgebra::from_vertical(Gf128::ONE)
        );
    }

    #[test]
    fn scale_vertical_distributes_over_add() {
        // (a + b) * s == a*s + b*s
        let mut rng = Rng::new(1213);
        let a = rng.ta();
        let b = rng.ta();
        let s = rng.f128();
        let lhs = (a.clone() + &b).scale_vertical(s);
        let rhs = a.scale_vertical(s) + &b.scale_vertical(s);
        assert_eq!(lhs, rhs);
    }

    #[test]
    fn fold_vertical_with_zero_coeffs_is_zero() {
        let mut rng = Rng::new(1415);
        let t = rng.ta();
        let zeros = vec![Gf128::ZERO; DEGREE];
        assert_eq!(t.fold_vertical(&zeros), Gf128::ZERO);
    }
}
