//! The committed witness: bits only.
//!
//! For every key-switching level `l` and gate `g` (an output of layer
//! `l + 1`) the witness holds the integer polynomials
//!
//! * the digits `w_{l,i}[g]`, `i ∈ S_l`, shifted by `2^(u−1)` into
//!   `[0, 2^u)`, `u = u_ks(l)`;
//! * the remainders `r_l[g][b]`, shifted into `[0, 2^u)`, `u = u_rs(l)`;
//! * the rescaled values `V_l[g][b] ∈ [0, q_{l+1})`.
//!
//! One BitZ column is one 16-bit limb plane of one polynomial: `N` limbs,
//! limb `k` (of coefficient `k`) at bits `16k … 16k + 15`. BitZ's rows are
//! therefore `(k, j)` with weight `α^k·2^j` at the hashing point `α`, and a
//! column's weight is its limb weight times whatever the claim puts on its
//! polynomial.
//!
//! Ranges cost nothing. A value `V` may be any integer (it is used modulo
//! `q_{l+1}`), so its limbs weigh `2^(16i)`. A digit or a remainder must lie
//! in `[0, 2^u)`: with `a = ⌈u/16⌉ − 1` its low limbs weigh `2^(16i)` and
//! its top limb weighs `t = ⌈(2^u − 2^(16a)) / (2^16 − 1)⌉ ≤ 2^(16a)`, so
//! that the integers the limbs can represent are exactly `[0, 2^(16a) +
//! t·(2^16 − 1))`: an interval that contains `[0, 2^u)` and exceeds it by
//! less than `2^16`.

use rayon::prelude::*;

use crate::circuit::{Model, Trace, ceil_log2};
use crate::hq::{D, H, Hq};
use crate::params::Params;

pub const LIMB_BITS: usize = 16;
/// The smallest commitment BitZ's embedded ladders cover, in `log₂` bits.
pub const MIN_LOG_BITS: usize = 22;
const LIMB_MASK: u128 = (1 << LIMB_BITS) - 1;

/// One committed polynomial of a gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Element {
    /// The digit of the `i`-th prime of the level's set.
    Digit(usize),
    Rem(usize),
    Val(usize),
}

/// The limb weights of an integer of `[0, 2^bits)` with an exact range.
pub fn exact_weights(bits: u32) -> Vec<u128> {
    assert!((1..=126).contains(&bits));
    let limbs = (bits as usize).div_ceil(LIMB_BITS);
    let full = limbs - 1;
    let mut weights: Vec<u128> = (0..full).map(|i| 1u128 << (LIMB_BITS * i)).collect();
    let low = 1u128 << (LIMB_BITS * full);
    weights.push(((1u128 << bits) - low).div_ceil(LIMB_MASK).max(1));
    weights
}

/// The limbs of `x < 2^bits` under [`exact_weights`].
pub fn exact_limbs(x: u128, weights: &[u128], out: &mut [u16]) {
    let full = weights.len() - 1;
    let top = (x / weights[full]).min(LIMB_MASK);
    let low = x - top * weights[full];
    debug_assert!(full == 0 && low == 0 || low >> (LIMB_BITS * full) == 0);
    for (i, slot) in out[..full].iter_mut().enumerate() {
        *slot = (low >> (LIMB_BITS * i) & LIMB_MASK) as u16;
    }
    out[full] = top as u16;
}

/// The plain limb weights `2^(16i)` of an integer below `2^bits`.
pub fn plain_weights(bits: u32) -> Vec<u128> {
    (0..(bits as usize).div_ceil(LIMB_BITS)).map(|i| 1u128 << (LIMB_BITS * i)).collect()
}

#[derive(Clone, Debug)]
pub struct LevelLayout {
    pub gates: usize,
    /// `S_l`.
    pub set: Vec<usize>,
    pub u_ks: u32,
    pub u_rs: u32,
    pub digit_weights: Vec<u128>,
    pub rem_weights: Vec<u128>,
    pub val_weights: Vec<u128>,
    /// The columns of one gate.
    pub per_gate: usize,
    /// The first column of the level.
    pub base: usize,
}

impl LevelLayout {
    /// The first column of an element within its gate, and its limb weights.
    pub fn element(&self, element: Element) -> (usize, &[u128]) {
        let (digits, rems) = (self.digit_weights.len(), self.rem_weights.len());
        match element {
            Element::Digit(i) => (i * digits, &self.digit_weights),
            Element::Rem(b) => (self.set.len() * digits + b * rems, &self.rem_weights),
            Element::Val(b) => (self.set.len() * digits + 2 * rems + b * self.val_weights.len(), &self.val_weights),
        }
    }

    pub fn column(&self, gate: usize, element: Element) -> usize {
        self.base + gate * self.per_gate + self.element(element).0
    }
}

#[derive(Clone, Debug)]
pub struct WitnessLayout {
    pub n: usize,
    pub levels: Vec<LevelLayout>,
    /// The columns in use; the rest of the `2^log_columns` are zero.
    pub used: usize,
    pub log_rows: usize,
    pub log_columns: usize,
}

impl WitnessLayout {
    pub fn new(params: &Params, model: &Model) -> Self {
        let levels = params.num_levels();
        assert!(levels >= 2, "a network of at least three layers");
        let mut out = Vec::new();
        let mut base = 0;
        for level in 0..levels - 1 {
            let set = params.levels[level].clone();
            let (u_ks, u_rs) = (params.u_ks(level), params.u_rs(level));
            let digit_weights = exact_weights(u_ks);
            let rem_weights = exact_weights(u_rs);
            let val_weights = plain_weights(params.u_level(level + 1));
            let per_gate = set.len() * digit_weights.len() + 2 * rem_weights.len() + 2 * val_weights.len();
            let gates = model.layers[level + 1].n_out;
            out.push(LevelLayout { gates, set, u_ks, u_rs, digit_weights, rem_weights, val_weights, per_gate, base });
            base += gates * per_gate;
        }
        let log_rows = ceil_log2(params.n) + 4;
        let log_columns = ceil_log2(base).max(MIN_LOG_BITS.saturating_sub(log_rows));
        Self { n: params.n, levels: out, used: base, log_rows, log_columns }
    }

    pub fn columns(&self) -> usize {
        1 << self.log_columns
    }

    /// The committed bits: one vector of `N/4` words per column.
    pub fn build(&self, trace: &Trace) -> Vec<Vec<u64>> {
        let n = self.n;
        let words = n * LIMB_BITS / 64;
        let mut columns = vec![vec![0u64; words]; self.columns()];
        for (level, layout) in self.levels.iter().enumerate() {
            let width = layout.set.len();
            let (digits, rems, vals) = (&trace.digits[level], &trace.rems[level], &trace.vals[level]);
            let (shift_ks, shift_rs) = (1i128 << (layout.u_ks - 1), 1i128 << (layout.u_rs - 1));
            columns[layout.base..layout.base + layout.gates * layout.per_gate]
                .par_chunks_mut(layout.per_gate)
                .enumerate()
                .for_each(|(g, gate)| {
                    let mut limbs = [0u16; 8];
                    let put = |gate: &mut [Vec<u64>], first: usize, count: usize, k: usize, limbs: &[u16]| {
                        for (i, &limb) in limbs[..count].iter().enumerate() {
                            gate[first + i][k / 4] |= u64::from(limb) << (LIMB_BITS * (k % 4));
                        }
                    };
                    for i in 0..width {
                        let (first, weights) = layout.element(Element::Digit(i));
                        for k in 0..n {
                            let x = i128::from(digits[(g * width + i) * n + k]) + shift_ks;
                            debug_assert!(x >= 0 && x >> layout.u_ks == 0);
                            exact_limbs(x as u128, weights, &mut limbs);
                            put(gate, first, weights.len(), k, &limbs);
                        }
                    }
                    for b in 0..2 {
                        let (first, weights) = layout.element(Element::Rem(b));
                        for k in 0..n {
                            let x = rems[(g * 2 + b) * n + k] + shift_rs;
                            debug_assert!(x >= 0 && x >> layout.u_rs == 0);
                            exact_limbs(x as u128, weights, &mut limbs);
                            put(gate, first, weights.len(), k, &limbs);
                        }
                        let (first, weights) = layout.element(Element::Val(b));
                        for k in 0..n {
                            let x = vals[(g * 2 + b) * n + k];
                            for (i, slot) in limbs[..weights.len()].iter_mut().enumerate() {
                                *slot = (x >> (LIMB_BITS * i) & LIMB_MASK) as u16;
                            }
                            put(gate, first, weights.len(), k, &limbs);
                        }
                    }
                });
        }
        columns
    }

    /// The hash of every committed polynomial from the hashes of the
    /// columns: `[level][gate][element]` in the order digits, remainders,
    /// values.
    pub fn element_hashes(&self, hq: &Hq, column_hashes: &[H]) -> Vec<Vec<H>> {
        self.levels
            .iter()
            .map(|layout| {
                let per = layout.set.len() + 4;
                let mut out = vec![H::ZERO; layout.gates * per];
                out.par_chunks_mut(per).enumerate().for_each(|(g, dst)| {
                    for (slot, element) in dst.iter_mut().zip(layout.elements()) {
                        let (first, weights) = layout.element(element);
                        let column = layout.base + g * layout.per_gate + first;
                        let mut acc = H::ZERO;
                        for (i, &weight) in weights.iter().enumerate() {
                            let term = hq.mul_scalar(&column_hashes[column + i], &hq.scalar_from_u128(weight));
                            acc = hq.add(&acc, &term);
                        }
                        *slot = acc;
                    }
                });
                out
            })
            .collect()
    }
}

impl LevelLayout {
    /// The elements of a gate, in the order of [`WitnessLayout::element_hashes`].
    pub fn elements(&self) -> Vec<Element> {
        let mut out: Vec<Element> = (0..self.set.len()).map(Element::Digit).collect();
        out.extend([Element::Rem(0), Element::Rem(1), Element::Val(0), Element::Val(1)]);
        out
    }

    /// The index of an element in that order.
    pub fn slot(&self, element: Element) -> usize {
        match element {
            Element::Digit(i) => i,
            Element::Rem(b) => self.set.len() + b,
            Element::Val(b) => self.set.len() + 2 + b,
        }
    }
}

/// A claim on the committed witness: `∑_g eq(point, g)·h_α(element of gate
/// g) = value`, the element in its committed (shifted) form.
#[derive(Clone, Debug)]
pub struct WitnessClaim {
    pub level: usize,
    pub element: Element,
    pub point: Vec<H>,
    pub value: H,
}

/// The column weights of `∑_t β^t·claim_t` and its value.
pub fn column_weights(hq: &Hq, layout: &WitnessLayout, claims: &[WitnessClaim], beta: &H) -> (Vec<H>, H) {
    let mut weights = vec![H::ZERO; layout.columns()];
    let (mut value, mut power) = (H::ZERO, hq.one());
    for claim in claims {
        let level = &layout.levels[claim.level];
        let eq = hq.eq_table(&claim.point);
        let (first, limb_weights) = level.element(claim.element);
        let scalars: Vec<_> = limb_weights.iter().map(|&w| hq.scalar_from_u128(w)).collect();
        for g in 0..level.gates {
            let coefficient = hq.mul(&power, &eq[g]);
            let column = level.base + g * level.per_gate + first;
            for (i, scalar) in scalars.iter().enumerate() {
                let term = hq.mul_scalar(&coefficient, scalar);
                weights[column + i] = hq.add(&weights[column + i], &term);
            }
        }
        value = hq.add(&value, &hq.mul(&power, &claim.value));
        power = hq.mul(&power, beta);
    }
    (weights, value)
}

/// The layout of a committed quotient. `Q ∈ H_q[Y]` has at most `N`
/// coefficients, each of `D` residues at every prime; one column is one
/// 16-bit limb plane of one coordinate at one prime, on the rows of the
/// witness (`(k, j)` with weight `α^k·2^j`). Any limbs are a quotient: its
/// residues are used modulo their prime.
#[derive(Clone, Debug)]
pub struct QuotientLayout {
    pub n: usize,
    /// Per prime: its first column and the limbs of a residue.
    pub primes: Vec<(usize, usize)>,
    pub used: usize,
    pub log_rows: usize,
    pub log_columns: usize,
}

impl QuotientLayout {
    pub fn new(params: &Params) -> Self {
        let mut primes = Vec::new();
        let mut base = 0;
        for &prime in &params.primes {
            let limbs = ((64 - prime.leading_zeros()) as usize).div_ceil(LIMB_BITS);
            primes.push((base, limbs));
            base += D * limbs;
        }
        let log_rows = ceil_log2(params.n) + 4;
        let log_columns = ceil_log2(base).max(MIN_LOG_BITS.saturating_sub(log_rows));
        Self { n: params.n, primes, used: base, log_rows, log_columns }
    }

    pub fn columns(&self) -> usize {
        1 << self.log_columns
    }

    /// The committed bits of `Q`.
    pub fn build(&self, quotient: &[H]) -> Vec<Vec<u64>> {
        assert!(quotient.len() <= self.n);
        let words = self.n * LIMB_BITS / 64;
        let mut columns = vec![vec![0u64; words]; self.columns()];
        for (u, &(base, limbs)) in self.primes.iter().enumerate() {
            for d in 0..D {
                for i in 0..limbs {
                    let column = &mut columns[base + d * limbs + i];
                    for (k, value) in quotient.iter().enumerate() {
                        let limb = value.0[u][d] >> (LIMB_BITS * i) & LIMB_MASK as u64;
                        column[k / 4] |= limb << (LIMB_BITS * (k % 4));
                    }
                }
            }
        }
        columns
    }

    /// The column weights of the claim `Q(α)`: limb `i` of coordinate `d`
    /// at prime `u` weighs `2^(16i)·X^d` at that prime and zero elsewhere.
    pub fn weights(&self, hq: &Hq) -> Vec<H> {
        let mut weights = vec![H::ZERO; self.columns()];
        for (u, &(base, limbs)) in self.primes.iter().enumerate() {
            for d in 0..D {
                for i in 0..limbs {
                    weights[base + d * limbs + i].0[u][d] = hq.moduli[u].reduce(1u64 << (LIMB_BITS * i));
                }
            }
        }
        weights
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_limbs_cover_the_range_and_nothing_far_above() {
        for bits in [1u32, 15, 16, 17, 33, 45, 48, 50, 64, 91, 126] {
            let weights = exact_weights(bits);
            let full = weights.len() - 1;
            assert!(weights[full] <= 1 << (LIMB_BITS * full));
            let max = (1u128 << (LIMB_BITS * full)) - 1 + weights[full] * LIMB_MASK;
            assert!(max >= (1u128 << bits) - 1 && max < (1u128 << bits) + (1 << LIMB_BITS));
            let value = |limbs: &[u16]| limbs.iter().zip(&weights).map(|(&l, &w)| u128::from(l) * w).sum::<u128>();
            let mut limbs = vec![0u16; weights.len()];
            let top = (1u128 << bits) - 1;
            for x in [0, 1, top / 3, top / 2 + 1, top - 1, top] {
                exact_limbs(x, &weights, &mut limbs);
                assert_eq!(value(&limbs), x, "bits {bits}");
            }
        }
    }
}
