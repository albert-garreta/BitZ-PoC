//! From a tensor claim over `H_q` on committed bits to a BitZ claim over a
//! random prime field.
//!
//! The committed bits form `ℓ₂` columns of `G` groups of `W` bits; group `g`
//! of column `c` is the integer `f[c][g] < 2^W`. The claim is
//!
//! ```text
//!     ∑_c v[c] · ∑_g a[g] · f[c][g] = μ      in H_q,
//! ```
//!
//! with row weights `a[g] ∈ H_q` and column weights `v[c] ∈ H_q`. Let `A_g`,
//! `V_c ∈ Z[X]` be the lifts of `a[g]`, `v[c]` with coefficients in `[0, q)`
//! and degree below 4, and
//!
//! ```text
//!     U_c(X) = ∑_g A_g(X)·f[c][g],        μ'(X) = ∑_c V_c(X)·U_c(X)  ∈ Z[X],
//! ```
//!
//! of degree at most 6 with coefficients below `4·q²·2^W·G·ℓ₂`. The prover
//! sends `μ'`; the verifier checks the bound and `μ' ≡ μ (mod q, φ)`, then
//! both draw a prime `q'` and a point `x ∈ F_q'` and the claim becomes
//!
//! ```text
//!     ∑_{c, g, j} V_c(x) · A_g(x)·2^j · bit[c][g·W + j] = μ'(x)   in F_q',
//! ```
//!
//! which is a row ⊗ column claim of BitZ. If the sent `μ'` is not the true
//! integer polynomial, their difference is a nonzero polynomial with
//! coefficients below the bound: it survives the reduction modulo a random
//! prime except with probability (bound bits / prime bits) / (number of
//! primes), and then vanishes at `x` with probability at most `6/q'`.

use bitz::ligerito_flock::FlockCommitHint;
use bitz::piop::spartan::protocol::bitz_opener::{
    BitZOpener, BitZOpeningProof, Commitment, ExternalProverRound0, ExternalVerifierRound0,
};
use bitz::prime_sampling::{sample_prime_with_bits, sample_residue};
use bitz::transcript::traits::Transcript;
use rayon::prelude::*;

use crate::ckks::Crt;
use crate::hq::{D, H, Hq};
use crate::zq::Modulus;

/// An unsigned integer below `2^320`, least significant word first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U320(pub [u64; 5]);

impl U320 {
    pub const BYTES: usize = 40;

    /// `self += a·b` for `b` of three words.
    pub fn add_mul(&mut self, a: u128, b: &[u64; 3]) {
        let a = [a as u64, (a >> 64) as u64];
        for (i, &ai) in a.iter().enumerate() {
            if ai == 0 {
                continue;
            }
            let mut carry = 0u128;
            for (j, &bj) in b.iter().enumerate() {
                let t = u128::from(self.0[i + j]) + u128::from(ai) * u128::from(bj) + carry;
                self.0[i + j] = t as u64;
                carry = t >> 64;
            }
            let mut k = i + 3;
            while carry != 0 {
                assert!(k < 5, "a 320-bit overflow");
                let t = u128::from(self.0[k]) + carry;
                self.0[k] = t as u64;
                carry = t >> 64;
                k += 1;
            }
        }
    }

    pub fn bits(&self) -> u32 {
        for k in (0..5).rev() {
            if self.0[k] != 0 {
                return 64 * k as u32 + 64 - self.0[k].leading_zeros();
            }
        }
        0
    }

    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut out = [0u8; Self::BYTES];
        for (chunk, word) in out.chunks_exact_mut(8).zip(&self.0) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

/// `x mod p` for an integer given by words, least significant first.
pub fn rem_words(words: &[u64], modulus: &Modulus) -> u64 {
    let mut acc = 0u64;
    for &word in words.iter().rev() {
        acc = modulus.reduce_u128(u128::from(acc) << 64 | u128::from(word));
    }
    acc
}

/// The lift of an element of `H_q`: coefficient `i` in `[0, q)`.
pub fn lift(crt: &Crt, value: &H) -> [u128; D] {
    let primes = crt.moduli.len();
    let mut residues = [0u64; crate::hq::MAX_PRIMES];
    let mut out = [0u128; D];
    for (i, slot) in out.iter_mut().enumerate() {
        for u in 0..primes {
            residues[u] = value.0[u][i];
        }
        *slot = crt.lift(&residues[..primes]);
    }
    out
}

pub fn lift_all(crt: &Crt, values: &[H]) -> Vec<[u128; D]> {
    values.par_iter().map(|value| lift(crt, value)).collect()
}

/// `U_c(X)`: four coefficients of three words.
pub type Fold = [[u64; 3]; D];

/// `U_c` for every column: `column[c]` holds `rows.len()` groups of `width`
/// bits (`width` divides 64), group `g` at bit `g·width`.
pub fn fold_columns(columns: &[Vec<u64>], width: usize, rows: &[[u128; D]]) -> Vec<Fold> {
    assert!(64 % width == 0 && width <= 16);
    assert!(rows.len() <= 1 << 20, "the fold accumulators hold 2^20 groups");
    let per_word = 64 / width;
    let mask = (1u64 << width) - 1;
    let low: Vec<[u64; D]> = rows.iter().map(|r| r.map(|x| x as u64)).collect();
    let high: Vec<[u64; D]> = rows.iter().map(|r| r.map(|x| (x >> 64) as u64)).collect();
    columns
        .par_iter()
        .map(|column| {
            assert_eq!(column.len() * per_word, rows.len());
            let (mut acc_low, mut acc_high) = ([0u128; D], [0u128; D]);
            for (index, &word) in column.iter().enumerate() {
                if word == 0 {
                    continue;
                }
                for t in 0..per_word {
                    let limb = u128::from(word >> (t * width) & mask);
                    if limb == 0 {
                        continue;
                    }
                    let g = index * per_word + t;
                    for i in 0..D {
                        acc_low[i] += u128::from(low[g][i]) * limb;
                        acc_high[i] += u128::from(high[g][i]) * limb;
                    }
                }
            }
            let mut out = [[0u64; 3]; D];
            for i in 0..D {
                let middle = (acc_low[i] >> 64) + (acc_high[i] & u128::from(u64::MAX));
                out[i] = [
                    acc_low[i] as u64,
                    middle as u64,
                    ((acc_high[i] >> 64) + (middle >> 64)) as u64,
                ];
            }
            out
        })
        .collect()
}

/// `U_c` modulo every prime: the element `∑_g a[g]·f[c][g]` of `H_q`.
pub fn fold_to_h(hq: &Hq, fold: &Fold) -> H {
    let mut out = H::ZERO;
    for (u, modulus) in hq.moduli.iter().enumerate() {
        for i in 0..D {
            out.0[u][i] = rem_words(&fold[i], modulus);
        }
    }
    out
}

/// `μ'(X) = ∑_c V_c(X)·U_c(X)`.
pub fn mu_prime(folds: &[Fold], columns: &[[u128; D]]) -> [U320; 2 * D - 1] {
    assert_eq!(folds.len(), columns.len());
    let mut mu = [U320::default(); 2 * D - 1];
    for (fold, weight) in folds.iter().zip(columns) {
        for i in 0..D {
            if weight[i] == 0 {
                continue;
            }
            for k in 0..D {
                mu[i + k].add_mul(weight[i], &fold[k]);
            }
        }
    }
    mu
}

/// `μ' mod (q, φ)`.
pub fn mu_to_h(hq: &Hq, mu: &[U320; 2 * D - 1]) -> H {
    let mut out = H::ZERO;
    for (u, modulus) in hq.moduli.iter().enumerate() {
        let residues: Vec<u64> = mu.iter().map(|c| rem_words(&c.0, modulus)).collect();
        for i in 0..D {
            out.0[u][i] = if i + D < 2 * D - 1 {
                modulus.add(residues[i], modulus.mul(hq.c[u], residues[i + D]))
            } else {
                residues[i]
            };
        }
    }
    out
}

/// The bits a coefficient of an honest `μ'` has at most.
pub fn mu_bound_bits(q: u128, width: usize, groups: usize, columns: usize) -> u32 {
    let q_bits = 128 - q.leading_zeros();
    2 * q_bits + width as u32 + (groups.max(2) - 1).ilog2() + 1 + (columns.max(2) - 1).ilog2() + 1 + 2
}

/// The opening of one tensor claim.
#[derive(Clone, Debug)]
pub struct TensorOpening {
    pub mu: [U320; 2 * D - 1],
    pub proof: BitZOpeningProof,
}

impl TensorOpening {
    pub fn size_bytes(&self) -> usize {
        (2 * D - 1) * U320::BYTES + self.proof.to_bytes().len()
    }
}

struct Projection {
    q: u128,
    rows: Vec<u128>,
    columns: Vec<u128>,
    target: u128,
}

/// Absorbs `μ'`, draws the prime and the point, and evaluates the lifts.
fn project<T: Transcript>(
    transcript: &mut T,
    opener: &BitZOpener,
    rows: &[[u128; D]],
    width: usize,
    columns: &[[u128; D]],
    mu: &[U320; 2 * D - 1],
) -> Result<Projection, String> {
    transcript.absorb_slice(b"vcryptonets/lift/v1");
    for coefficient in mu {
        transcript.absorb_slice(&coefficient.to_bytes());
    }
    let q = sample_prime_with_bits(transcript, opener.external_prime_bits())
        .map_err(|error| format!("prime sampling: {error:?}"))?;
    let x = sample_residue(transcript, q);
    let ctx = field::FpCtx::<2>::from_prime_u128(q);
    let x_factor = ctx.prepare_multiplier_u128(x);
    let horner = |coefficients: &[u128]| -> u128 {
        let mut acc = 0u128;
        for &c in coefficients.iter().rev() {
            acc = ctx.add_canonical_u128(ctx.mul_canonical_u128(acc, &x_factor), c);
        }
        acc
    };
    let evaluate = |value: &[u128; D]| -> u128 { horner(&value.map(|c| ctx.reduce_u128(c))) };
    let row_values: Vec<u128> = rows.par_iter().map(evaluate).collect();
    let mut row_weights = vec![0u128; rows.len() * width];
    row_weights.par_chunks_mut(width).zip(row_values.par_iter()).for_each(|(dst, &value)| {
        let mut current = value;
        for slot in dst {
            *slot = current;
            current = ctx.add_canonical_u128(current, current);
        }
    });
    let column_weights: Vec<u128> = columns.par_iter().map(evaluate).collect();
    let radix = ctx.prepare_multiplier_u128(1u128 << 64);
    let reduced: Vec<u128> = mu
        .iter()
        .map(|coefficient| {
            let mut acc = 0u128;
            for &word in coefficient.0.iter().rev() {
                acc = ctx.add_canonical_u128(ctx.mul_canonical_u128(acc, &radix), u128::from(word));
            }
            acc
        })
        .collect();
    Ok(Projection { q, rows: row_weights, columns: column_weights, target: horner(&reduced) })
}

/// Opens `∑_c col[c]·∑_g row[g]·f[c][g]` on the bits of `hint`, with the
/// column folds `U_c` already computed against the lifts of `row`.
#[allow(clippy::too_many_arguments)]
pub fn prove_tensor<T: Transcript + Send>(
    crt: &Crt,
    opener: &BitZOpener,
    hint: &FlockCommitHint,
    round0: ExternalProverRound0,
    transcript: &mut T,
    row_lift: &[[u128; D]],
    width: usize,
    col: &[H],
    folds: &[Fold],
) -> Result<TensorOpening, String> {
    assert_eq!(row_lift.len() * width, opener.shape().rows());
    assert_eq!(col.len(), opener.shape().columns());
    let col_lift = lift_all(crt, col);
    let mu = mu_prime(folds, &col_lift);
    let projection = project(transcript, opener, row_lift, width, &col_lift, &mu)?;
    let proof = opener
        .prove_external(
            transcript,
            hint,
            round0,
            projection.q,
            projection.rows,
            projection.columns,
            projection.target,
        )
        .map_err(|error| format!("BitZ opening: {error:?}"))?;
    Ok(TensorOpening { mu, proof })
}

/// Verifies an opening of `∑_c col[c]·∑_g row[g]·f[c][g] = value`.
#[allow(clippy::too_many_arguments)]
pub fn verify_tensor<T: Transcript + Send>(
    hq: &Hq,
    crt: &Crt,
    opener: &BitZOpener,
    commitment: &Commitment,
    round0: ExternalVerifierRound0,
    transcript: &mut T,
    row: &[H],
    width: usize,
    col: &[H],
    value: &H,
    opening: &TensorOpening,
) -> Result<(), String> {
    if row.len() * width != opener.shape().rows() || col.len() != opener.shape().columns() {
        return Err("a tensor claim of the wrong shape".into());
    }
    let bound = mu_bound_bits(crt.product, width, row.len(), col.len());
    if opening.mu.iter().any(|coefficient| coefficient.bits() > bound) {
        return Err("a lifted coefficient above its bound".into());
    }
    if mu_to_h(hq, &opening.mu) != *value {
        return Err("the lifted claim does not reduce to the claimed value".into());
    }
    let (row_lift, col_lift) = (lift_all(crt, row), lift_all(crt, col));
    let projection = project(transcript, opener, &row_lift, width, &col_lift, &opening.mu)?;
    opener
        .verify_external(
            transcript,
            commitment,
            round0,
            projection.q,
            projection.rows,
            projection.columns,
            projection.target,
            &opening.proof,
        )
        .map_err(|error| format!("BitZ opening: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ckks::Prng;
    use bitz::IntegerMatrixLayout;
    use bitz::piop::spartan::protocol::bitz_opener::BitZLigerito;
    use bitz::transcript::Blake3Transcript;

    fn random_h(hq: &Hq, rng: &mut Prng) -> H {
        let mut out = H::ZERO;
        for (u, m) in hq.moduli.iter().enumerate() {
            for i in 0..D {
                out.0[u][i] = rng.below(m.p);
            }
        }
        out
    }

    #[test]
    fn wide_arithmetic() {
        let mut x = U320::default();
        let b = [u64::MAX, u64::MAX, u64::MAX];
        x.add_mul(u128::MAX, &b);
        // (2^128 − 1)(2^192 − 1) = 2^320 − 2^192 − 2^128 + 1.
        assert_eq!(x.0, [1, 0, u64::MAX, u64::MAX - 1, u64::MAX]);
        assert_eq!(x.bits(), 320);
        let modulus = Modulus::new(crate::zq::prime_below(45.0, 512, &[]));
        let expected = {
            let mut acc = 0u128;
            for &word in x.0.iter().rev() {
                for bit in (0..64).rev() {
                    acc = (2 * acc + u128::from(word >> bit & 1)) % u128::from(modulus.p);
                }
            }
            acc as u64
        };
        assert_eq!(rem_words(&x.0, &modulus), expected);
    }

    /// A tensor claim over `H_q` on random bits opens and verifies; a wrong
    /// value and a wrong lift are rejected.
    #[test]
    fn a_tensor_claim_opens() {
        let primes = [
            crate::zq::prime_below(45.0, 512, &[]),
            crate::zq::prime_below(44.0, 512, &[]),
        ];
        let (hq, crt) = (Hq::new(&primes), Crt::new(&primes));
        let (width, groups, log_columns) = (16usize, 1usize << 9, 9usize);
        let layout = IntegerMatrixLayout { row_vars: 13, col_vars: log_columns };
        let opener = BitZOpener::new(layout, BitZLigerito::Fast, 100).unwrap();
        let mut rng = Prng::new(3, "tensor");
        let columns: Vec<Vec<u64>> = (0..1usize << log_columns)
            .map(|c| (0..groups * width / 64).map(|_| if c % 3 == 2 { 0 } else { rng.next_u64() }).collect())
            .collect();
        let row: Vec<H> = (0..groups).map(|_| random_h(&hq, &mut rng)).collect();
        let col: Vec<H> = (0..1usize << log_columns).map(|_| random_h(&hq, &mut rng)).collect();
        // The value, directly in H_q.
        let mut value = H::ZERO;
        for (c, column) in columns.iter().enumerate() {
            let mut inner = H::ZERO;
            for (g, weight) in row.iter().enumerate() {
                let limb = column[g / 4] >> (16 * (g % 4)) & 0xffff;
                inner = hq.add(&inner, &hq.mul_small(weight, limb as i64));
            }
            value = hq.add(&value, &hq.mul(&col[c], &inner));
        }
        let hint = opener.commit(columns).unwrap();
        let row_lift = lift_all(&crt, &row);
        let folds = fold_columns(hint.rows(), width, &row_lift);
        let direct = {
            let mut acc = H::ZERO;
            for (fold, weight) in folds.iter().zip(&col) {
                acc = hq.add(&acc, &hq.mul(weight, &fold_to_h(&hq, fold)));
            }
            acc
        };
        assert_eq!(direct, value);

        let mut prover = Blake3Transcript::new();
        let round0 = opener.bind_external_prover(&mut prover, &hint).unwrap();
        let opening =
            prove_tensor(&crt, &opener, &hint, round0, &mut prover, &row_lift, width, &col, &folds).unwrap();
        assert_eq!(mu_to_h(&hq, &opening.mu), value);

        let check = |value: &H, opening: &TensorOpening| {
            let mut verifier = Blake3Transcript::new();
            let round0 =
                opener.bind_external_verifier(&mut verifier, &hint.commitment, &opening.proof).unwrap();
            verify_tensor(
                &hq,
                &crt,
                &opener,
                &hint.commitment,
                round0,
                &mut verifier,
                &row,
                width,
                &col,
                value,
                opening,
            )
        };
        check(&value, &opening).unwrap();
        assert!(check(&hq.add(&value, &hq.one()), &opening).is_err());
        // A lift that reduces to the same value but is another integer
        // polynomial: add q to one coefficient.
        let mut forged = opening.clone();
        let q = crt.product;
        forged.mu[0].add_mul(q, &[1, 0, 0]);
        assert_eq!(mu_to_h(&hq, &forged.mu), value);
        assert!(check(&value, &forged).is_err());
    }
}
