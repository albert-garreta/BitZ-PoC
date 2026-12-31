//! Their fold round (step 3): send the integer column folds, derive the
//! images, take the batching point.

use crypto_bigint::{NonZero, U128};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::cfg_into_iter;
use crate::utils::parallel::{wide_from, wide_if};

use super::forest::NibbleRows;
use super::params::{BitZParams, ClaimError, LinearClaim, Shape};
use super::transcript::{ProverState, VerifierState};
use super::{BitZProver, BitZVerifier};
use super::FixedBasePow;
use field::Gf128 as Gf;

/// A fold the prover cannot produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The claim is invalid under the prover's active parameters.
    Claim(ClaimError),
    ShapeMismatch,
}

/// A fold the verifier rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveError {
    /// The claim is invalid under the verifier's active parameters.
    Claim(ClaimError),
    /// A record is missing or does not decode.
    MalformedProof,
    /// A fold is above `k_1 (q - 1)`, where its image stops determining it.
    FoldOutOfRange,
    /// The folds do not reconstruct the claimed target.
    TargetMismatch,
}

/// The state both sides hold once the fold round closes. Only `folds` is
/// transmitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fold {
    /// The column folds `eta_j`, as integers.
    pub folds: Vec<u128>,
    /// `g^{eta_j}` over `j`, derived on both sides.
    pub images: Vec<Gf>,
    /// `y_i = g^{w_i}`, one per row.
    pub row_images: Vec<Gf>,
    /// The challenge drawn after the folds are bound.
    pub zeta: Vec<Gf>,
    /// The batched output claim: the multilinear extension of the images at
    /// `zeta`.
    pub e0: Gf,
}

/// `eta_j = sum_i w_i f_ij` over the integers, from one column's bit row
/// (64 bits per word, bit `i` of the column at word `i / 64`).
pub fn fold_column(row: &[u64], exponents: &[u128]) -> u128 {
    let mut total = 0u128;
    for (word_index, &word) in row.iter().enumerate() {
        let mut remaining = word;
        while remaining != 0 {
            total += exponents[word_index * 64 + remaining.trailing_zeros() as usize];
            remaining &= remaining - 1;
        }
    }
    total
}

/// Every column's fold, in column order — the same integers
/// [`fold_column`] produces one bit at a time, through digit tables:
/// `T[d][v] = Σ_{i ∈ bits(v)} w_{D·d + i}` for every `D`-bit digit
/// position `d` of the rows, then one pass over the words, a block of
/// columns at a time with every accumulator of the block live — for word
/// `wi` the word's `64/D` tables are in L1 and each column adds one entry
/// per digit, a fixed trip count. (The crate's
/// [`crate::ligerito::fold_values_bits`] streams its whole table once per
/// 32-column block and exits its digit loop on a data-dependent count; at
/// `2^28` bits it measured 11 ms against 7.3 here.)
pub fn fold_columns(shape: &Shape, rows: &[Vec<u64>], exponents: &[u128]) -> Vec<u128> {
    let cols = shape.columns();
    assert_eq!(rows.len(), cols);
    let words = shape.rows() / 64;
    assert!(rows.iter().all(|row| row.len() == words));
    assert_eq!(exponents.len(), shape.rows());
    fold_columns_digits::<FOLD_DIGIT_BITS>(rows, exponents, words, cols)
}

/// The digit width of [`fold_columns`]'s tables: nibbles, 16-entry tables,
/// `rows/4` of them (8 MB at `2^17` rows). Byte tables (64 MB) measured
/// the same speed at `2^28` bits and cost their first touch.
const FOLD_DIGIT_BITS: usize = 4;

/// Columns per block of [`fold_columns`]'s pass: a block's word lines and
/// a task's tables stay in L1 (2048 columns at once measured 9.0 ms
/// against 7.3 with 128 at `2^28` bits).
const FOLD_COLUMN_BLOCK: usize = 128;

fn fold_columns_digits<const D: usize>(
    rows: &[Vec<u64>],
    exponents: &[u128],
    words: usize,
    cols: usize,
) -> Vec<u128> {
    const { assert!(D == 4 || D == 8) };
    let per_word = 64 / D;
    let entries = 1usize << D;
    let digits = words * per_word;
    // The tables, digit-major: `tbl[(d ≪ D) | v]`.
    let mut tbl: Vec<u128> = Vec::with_capacity(digits * entries);
    let spare = &mut tbl.spare_capacity_mut()[..digits * entries];
    crate::cfg_chunks_mut!(spare, entries).enumerate().for_each(|(d, table)| {
        let base = d * D;
        table[0].write(0);
        for v in 1..entries {
            // `T[v] = T[v without its lowest bit] + that bit's weight`.
            let lower = unsafe { table[v & (v - 1)].assume_init() };
            table[v].write(lower.wrapping_add(exponents[base + v.trailing_zeros() as usize]));
        }
    });
    // SAFETY: every entry of every table was written above.
    unsafe { tbl.set_len(digits * entries) };
    let mask = (entries - 1) as u64;

    // One accumulator per column, the words split across tasks (each
    // task's sums merged at the end — exact integers either way).
    let sum_words = |acc: &mut [u128], range: std::ops::Range<usize>| {
        for c0 in (0..cols).step_by(FOLD_COLUMN_BLOCK) {
            let c1 = (c0 + FOLD_COLUMN_BLOCK).min(cols);
            for wi in range.clone() {
                let tables = &tbl[wi * per_word * entries..(wi + 1) * per_word * entries];
                for c in c0..c1 {
                    let w = rows[c][wi];
                    let mut sum = 0u128;
                    for k in 0..per_word {
                        let v = ((w >> (k * D)) & mask) as usize;
                        sum = sum.wrapping_add(tables[(k << D) | v]);
                    }
                    acc[c] = acc[c].wrapping_add(sum);
                }
            }
        }
    };
    #[cfg(feature = "parallel")]
    {
        let threads = rayon::current_num_threads().max(1);
        let chunk = words.div_ceil(4 * threads).max(1);
        let partials: Vec<Vec<u128>> = (0..words.div_ceil(chunk))
            .into_par_iter()
            .map(|i| {
                let mut acc = vec![0u128; cols];
                sum_words(&mut acc, i * chunk..((i + 1) * chunk).min(words));
                acc
            })
            .collect();
        let mut out = vec![0u128; cols];
        for acc in partials {
            for (o, a) in out.iter_mut().zip(acc) {
                *o = o.wrapping_add(a);
            }
        }
        out
    }
    #[cfg(not(feature = "parallel"))]
    {
        let mut out = vec![0u128; cols];
        sum_words(&mut out, 0..words);
        out
    }
}

/// `g^{eta_j}`, one per column.
pub fn column_images(comb: &FixedBasePow, folds: &[u128]) -> Vec<Gf> {
    cfg_into_iter!(folds, 64).map(|&fold| comb.pow(fold)).collect()
}

/// `y_i = g^{w_i}`, one per row. The exponents are residues modulo `q`, so
/// the comb skips unused top byte windows for smaller moduli (`< 2^64`,
/// `< 2^112`, `< 2^120`).
pub fn row_images(comb: &FixedBasePow, exponents: &[u128], q: u128) -> Vec<Gf> {
    if q <= (1u128 << 64) {
        return cfg_into_iter!(exponents, 256)
            .map(|&exponent| comb.pow_below_2_64(exponent))
            .collect();
    }
    if q >> 112 == 0 {
        return cfg_into_iter!(exponents, 256)
            .map(|&exponent| comb.pow_below_2_112(exponent))
            .collect();
    }
    if q >> 120 == 0 {
        return cfg_into_iter!(exponents, 256)
            .map(|&exponent| comb.pow_below_2_120(exponent))
            .collect();
    }
    cfg_into_iter!(exponents, 256)
        .map(|&exponent| comb.pow(exponent))
        .collect()
}

/// The rows from which the verifier computes its row images next to the
/// absorption of the claim ([`row_images_alongside`]). At 2,048 rows (2^20
/// bits) the images are 25 µs of work, done on other threads within the
/// 33 µs the absorption takes; far below that, handing them over costs more
/// than computing them. Apple M5 Pro, 6 performance + 12 slower cores; a
/// wrong value costs speed only.
#[cfg(feature = "parallel")]
const ROW_IMAGES_ALONGSIDE_MIN: usize = 1 << 11;

/// Runs `absorb`, the absorption of `claim` into the transcript, on this
/// thread, and has the pool's other threads compute the claim's row images
/// meanwhile: they depend on the claim alone, and the absorption is one long
/// serial hash. `None` when the images were left for the fold round (one
/// thread, or few rows).
#[cfg(feature = "parallel")]
pub(crate) fn row_images_alongside(
    comb: &FixedBasePow,
    claim: &LinearClaim,
    q: u128,
    absorb: impl FnOnce(),
) -> Option<Vec<Gf>> {
    let exponents = claim.row_exponents();
    if exponents.len() < ROW_IMAGES_ALONGSIDE_MIN || rayon::current_num_threads() < 2 {
        absorb();
        return None;
    }
    let mut images = None;
    rayon::in_place_scope(|scope| {
        scope.spawn(|_| images = Some(row_images(comb, exponents, q)));
        absorb();
    });
    images
}

/// Without threads the images stay in the fold round.
#[cfg(not(feature = "parallel"))]
pub(crate) fn row_images_alongside(
    _comb: &FixedBasePow,
    _claim: &LinearClaim,
    _q: u128,
    absorb: impl FnOnce(),
) -> Option<Vec<Gf>> {
    absorb();
    None
}

/// The reconstruction `sum_j v^(2)_j pi_q(eta_j)` in `F_q`.
pub fn reconstruct(claim: &LinearClaim, folds: &[u128], q: u128) -> u128 {
    weighted_sum_mod(claim.column_weights(), folds, q)
}

/// `Σ_j weights[j] · (folds[j] mod q) mod q` over `u128` words. The
/// products `weights[j] · folds[j]` are summed as integers, in five 64-bit
/// limbs, and the sum is reduced once: it is congruent to the sum over the
/// reduced folds, and fewer than `2^64` products below `2^256` stay below
/// `2^320`. (A remainder per term — two of them, with the fold's — cost
/// most of the reconstruction.)
fn weighted_sum_mod(weights: &[u128], folds: &[u128], q: u128) -> u128 {
    const LOW: u128 = u64::MAX as u128;
    let mut acc = [0u64; 5];
    for (&weight, &fold) in weights.iter().zip(folds) {
        let (w0, w1) = (weight & LOW, weight >> 64);
        let (f0, f1) = (fold & LOW, fold >> 64);
        // weight · fold = p00 + (p01 + p10)·2^64 + p11·2^128, each below 2^128.
        let (p00, p01, p10, p11) = (w0 * f0, w0 * f1, w1 * f0, w1 * f1);
        // Every column is a sum of at most five values below 2^64.
        let t0 = u128::from(acc[0]) + (p00 & LOW);
        let t1 = u128::from(acc[1]) + (p00 >> 64) + (p01 & LOW) + (p10 & LOW) + (t0 >> 64);
        let t2 = u128::from(acc[2]) + (p01 >> 64) + (p10 >> 64) + (p11 & LOW) + (t1 >> 64);
        let t3 = u128::from(acc[3]) + (p11 >> 64) + (t2 >> 64);
        acc[0] = t0 as u64;
        acc[1] = t1 as u64;
        acc[2] = t2 as u64;
        acc[3] = t3 as u64;
        acc[4] += (t3 >> 64) as u64;
    }
    // acc = top·2^256 + high·2^128 + low; reduce from the top, 128 bits at
    // a time: `(top·2^128 + high) mod q`, then that with `low` below it.
    let modulus = NonZero::<U128>::new_unwrap(U128::from_u128(q));
    let pair = |hi: u64, lo: u64| U128::from_u128(u128::from(hi) << 64 | u128::from(lo));
    let upper = U128::rem_wide_vartime((pair(acc[3], acc[2]), pair(0, acc[4])), &modulus);
    u128::from(U128::rem_wide_vartime((pair(acc[1], acc[0]), upper), &modulus))
}

/// Fused verifier evaluation of `e0 = Σ_j eq(zeta, j) * g^{folds[j]}`:
/// avoids allocating `images: Vec<Gf>` and cloning/folding it inside `mle_eval`,
/// while selecting the tightest byte-window comb specialization for `fold_bound`.
fn fused_column_image_mle(
    comb: &FixedBasePow,
    folds: &[u128],
    zeta: &[Gf],
    fold_bound: u128,
) -> Gf {
    use field::Gf128Product;
    let eq = super::sumcheck::SplitEq::new(zeta);
    let lo_len = eq.lo.len();
    assert_eq!(folds.len(), lo_len * eq.hi.len());
    let eval_chunk = |hi: usize, chunk: &[u128]| -> Gf {
        let mut acc = Gf128Product::zero();
        if fold_bound < (1u128 << 64) {
            for (&f, &w) in chunk.iter().zip(&eq.lo) {
                acc ^= comb.pow_below_2_64(f).mul_unreduced(w);
            }
        } else if fold_bound < (1u128 << 112) {
            for (&f, &w) in chunk.iter().zip(&eq.lo) {
                acc ^= comb.pow_below_2_112(f).mul_unreduced(w);
            }
        } else if fold_bound < (1u128 << 120) {
            for (&f, &w) in chunk.iter().zip(&eq.lo) {
                acc ^= comb.pow_below_2_120(f).mul_unreduced(w);
            }
        } else {
            for (&f, &w) in chunk.iter().zip(&eq.lo) {
                acc ^= comb.pow(f).mul_unreduced(w);
            }
        }
        acc.reduce() * eq.hi[hi]
    };
    #[cfg(feature = "parallel")]
    if folds.len() >= 256 && eq.hi.len() >= 2 && rayon::current_num_threads() > 1 {
        return folds
            .par_chunks_exact(lo_len)
            .enumerate()
            .map(|(hi, chunk)| eval_chunk(hi, chunk))
            .reduce(Gf::zero, |a, b| a + b);
    }
    let mut sum = Gf::zero();
    for (hi, chunk) in folds.chunks_exact(lo_len).enumerate() {
        sum += eval_chunk(hi, chunk);
    }
    sum
}

fn finish_verifier(
    params: &BitZParams,
    comb: &FixedBasePow,
    claim: &LinearClaim,
    folds: Vec<u128>,
    zeta: Vec<Gf>,
    early_row_images: Option<Vec<Gf>>,
) -> Fold {
    assert_eq!(folds.len(), params.shape().columns());
    let e0 = fused_column_image_mle(comb, &folds, &zeta, params.fold_bound());
    let row_images = early_row_images
        .unwrap_or_else(|| row_images(comb, claim.row_exponents(), params.row_bound()));
    Fold {
        folds,
        images: Vec::new(),
        row_images,
        zeta,
        e0,
    }
}

fn finish(
    params: &BitZParams,
    comb: &FixedBasePow,
    claim: &LinearClaim,
    folds: Vec<u128>,
    zeta: Vec<Gf>,
    early_row_images: Option<Vec<Gf>>,
) -> Fold {
    let images = column_images(comb, &folds);
    let row_images = early_row_images
        .unwrap_or_else(|| row_images(comb, claim.row_exponents(), params.row_bound()));
    assert_eq!(images.len(), params.shape().columns());
    let e0 = super::sumcheck::mle_eval_gf(&images, &zeta);
    Fold {
        folds,
        images,
        row_images,
        zeta,
        e0,
    }
}

impl BitZProver {
    /// Runs the fold round: each fold as one 16-byte record, then `s`
    /// scalar squeezes.
    pub(crate) fn send_fold(
        &self,
        claim: &LinearClaim,
        rows: &[Vec<u64>],
        transcript: &mut ProverState,
    ) -> Result<Fold, SendError> {
        self.send_fold_with(claim, rows, None, transcript)
    }

    /// [`BitZProver::send_fold`], the folds read off the forest's nibble
    /// rows when it has them (the same integers).
    pub(crate) fn send_fold_with(
        &self,
        claim: &LinearClaim,
        rows: &[Vec<u64>],
        nibble: Option<&NibbleRows>,
        transcript: &mut ProverState,
    ) -> Result<Fold, SendError> {
        claim.validate(self.params()).map_err(SendError::Claim)?;
        let shape = self.params().shape();
        if rows.len() != shape.columns() {
            return Err(SendError::ShapeMismatch);
        }
        let started = std::time::Instant::now();
        let folds_wide = shape.log_rows() + shape.log_columns() >= wide_from::PASS_BITS;
        let folds = wide_if(folds_wide, || match nibble {
            Some(nibble) => nibble.column_folds(shape.log_rows(), claim.row_exponents(), shape.columns()),
            None => fold_columns(shape, rows, claim.row_exponents()),
        });
        super::trace("  column folds", started);
        // All the 16-byte records in one message: the sponge absorbs a
        // message's bytes with no framing and the narg string is their
        // concatenation, so this writes and absorbs exactly what one
        // message per fold does, without encoding each record twice into
        // a fresh vector.
        let records: Vec<u8> = folds.iter().flat_map(|fold| fold.to_le_bytes()).collect();
        transcript.prover_message(&records.as_slice());
        let zeta = transcript.native_vector(super::grinding::Stage::FoldPoint, shape.log_columns());
        let started = std::time::Instant::now();
        let fold = finish(self.params(), self.comb(), claim, folds, zeta, None);
        super::trace("  images", started);
        Ok(fold)
    }
}

impl BitZVerifier {
    /// Reads the fold round and checks it: range bound, reconstruction, then
    /// the challenge.
    pub(crate) fn receive_fold(
        &self,
        claim: &LinearClaim,
        transcript: &mut VerifierState<'_>,
    ) -> Result<Fold, ReceiveError> {
        self.receive_fold_with(claim, None, transcript)
    }

    /// [`BitZVerifier::receive_fold`], with the claim's row images when the
    /// caller has them already ([`row_images_alongside`]).
    pub(crate) fn receive_fold_with(
        &self,
        claim: &LinearClaim,
        row_images: Option<Vec<Gf>>,
        transcript: &mut VerifierState<'_>,
    ) -> Result<Fold, ReceiveError> {
        self.receive_fold_inner(claim, row_images, transcript, true)
    }

    /// Verifier fast path: fuses `column_images` and `mle_eval` into `e0`
    /// without materializing `Fold::images` (which the verifier never reads).
    pub(crate) fn receive_fold_for_verify_with(
        &self,
        claim: &LinearClaim,
        row_images: Option<Vec<Gf>>,
        transcript: &mut VerifierState<'_>,
    ) -> Result<Fold, ReceiveError> {
        self.receive_fold_inner(claim, row_images, transcript, false)
    }

    fn receive_fold_inner(
        &self,
        claim: &LinearClaim,
        row_images: Option<Vec<Gf>>,
        transcript: &mut VerifierState<'_>,
        keep_images: bool,
    ) -> Result<Fold, ReceiveError> {
        claim.validate(self.params()).map_err(ReceiveError::Claim)?;
        let shape = self.params().shape();
        let folds = transcript
            .prover_u128s(shape.columns())
            .map_err(|_| ReceiveError::MalformedProof)?;
        if folds.iter().any(|&fold| fold > self.params().fold_bound()) {
            return Err(ReceiveError::FoldOutOfRange);
        }
        if reconstruct(claim, &folds, self.params().q()) != claim.target() {
            return Err(ReceiveError::TargetMismatch);
        }
        let zeta = transcript
            .native_vector(super::grinding::Stage::FoldPoint, shape.log_columns())
            .map_err(|_| ReceiveError::MalformedProof)?;
        if keep_images {
            Ok(finish(self.params(), self.comb(), claim, folds, zeta, row_images))
        } else {
            Ok(finish_verifier(
                self.params(),
                self.comb(),
                claim,
                folds,
                zeta,
                row_images,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use num_bigint::BigUint;

    use super::{ClaimError, LinearClaim, ReceiveError, SendError, Shape, weighted_sum_mod};
    use crate::bitz::{
        BitZParams, BitZProver, BitZVerifier, Proof, WINDOW, build_kernel_prover, build_kernel_verifier,
    };

    #[test]
    fn fold_checks_active_claim_parameters_before_transcript_io() {
        let shape = Shape::new(7, 1).unwrap();
        let generator = crate::pcs::smallest_generator().into();
        let active = BitZParams::new(shape, 17, generator).unwrap();
        let prover = BitZProver::new(active, WINDOW);
        let verifier = BitZVerifier::new(active, WINDOW);
        let rows = vec![vec![0; shape.rows() / 64]; shape.columns()];
        for (claim_shape, row, column, target, error) in [
            (shape, 17, 0, 0, ClaimError::RowWeightOutOfRange),
            (shape, 0, 17, 0, ClaimError::ColumnWeightOutOfRange),
            (shape, 0, 0, 17, ClaimError::TargetOutOfRange),
            (
                Shape::new(8, 1).unwrap(),
                0,
                0,
                0,
                ClaimError::RowWeightCountMismatch,
            ),
            (
                Shape::new(7, 2).unwrap(),
                0,
                0,
                0,
                ClaimError::ColumnWeightCountMismatch,
            ),
        ] {
            // Valid under the constructor's parameters, invalid under the
            // parameters of the prover and verifier that receive the claim.
            let source = BitZParams::new(claim_shape, 31, generator).unwrap();
            let claim = LinearClaim::new(
                &source,
                vec![row; claim_shape.rows()],
                vec![column; claim_shape.columns()],
                target,
            )
            .unwrap();
            let mut pt = build_kernel_prover("fold-validation", "active-params");
            assert_eq!(
                prover.send_fold(&claim, &rows, &mut pt),
                Err(SendError::Claim(error))
            );
            let proof = pt.finish();
            assert_eq!(proof, Proof::default());
            let mut vt = build_kernel_verifier("fold-validation", "active-params", &proof);
            assert_eq!(
                verifier.receive_fold(&claim, &mut vt),
                Err(ReceiveError::Claim(error))
            );
        }
    }

    #[test]
    fn canonical_fold_roundtrips_under_active_parameters() {
        let shape = Shape::new(7, 1).unwrap();
        let generator = crate::pcs::smallest_generator().into();
        let source = BitZParams::new(shape, 31, generator).unwrap();
        let active = BitZParams::new(shape, 17, generator).unwrap();
        let mut rows = vec![vec![0; shape.rows() / 64]; shape.columns()];
        rows[0][0] = 1;
        let mut weights = vec![0; shape.rows()];
        weights[0] = 16;
        let claim = LinearClaim::new(&source, weights, vec![1, 16], 16).unwrap();
        let mut pt = build_kernel_prover("fold-validation", "canonical");
        let sent = BitZProver::new(active, WINDOW)
            .send_fold(&claim, &rows, &mut pt)
            .unwrap();
        let proof = pt.finish();
        let mut vt = build_kernel_verifier("fold-validation", "canonical", &proof);
        let received = BitZVerifier::new(active, WINDOW)
            .receive_fold(&claim, &mut vt)
            .unwrap();
        assert_eq!(sent.folds, vec![16, 0]);
        assert_eq!(sent, received);
        vt.check_eof().unwrap();
    }

    fn reference(weights: &[u128], folds: &[u128], q: u128) -> u128 {
        let modulus = BigUint::from(q);
        let mut acc = BigUint::from(0u8);
        for (&weight, &fold) in weights.iter().zip(folds) {
            acc += (BigUint::from(weight) * BigUint::from(fold % q)) % &modulus;
        }
        let digits = (acc % &modulus).to_u64_digits();
        let mut value = 0u128;
        for (i, d) in digits.iter().enumerate().take(2) {
            value |= u128::from(*d) << (64 * i);
        }
        value
    }

    /// The comb's short product is the power for every exponent: below
    /// `2^112`, where it leaves out the two top digits (with the highest
    /// digits it keeps zero, partly set and full), and above, where it
    /// takes the full product. The row images do not depend on which of the
    /// two the modulus selects.
    #[test]
    fn short_comb_product_is_the_power() {
        use super::{FixedBasePow, Gf, row_images};
        let generator: Gf = crate::pcs::smallest_generator().into();
        let comb = FixedBasePow::new(generator, 128, WINDOW);
        let power = |exponent: u128| {
            let (mut acc, mut base, mut e) = (Gf::ONE, generator, exponent);
            while e != 0 {
                if e & 1 == 1 {
                    acc = acc * base;
                }
                base = base * base;
                e >>= 1;
            }
            acc
        };
        let mut state = 0x243F_6A88_85A3_08D3u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut exponents: Vec<u128> = vec![
            0,
            1,
            255,
            1 << 63,
            1 << 64,
            1 << 103,
            1 << 104,
            (1 << 110) - 1,
            1 << 111,
            (1 << 112) - 1,
            1 << 112,
            1 << 120,
            1 << 127,
            u128::MAX,
        ];
        for bits in [61u32, 96, 104, 105, 110, 112, 113, 128] {
            for _ in 0..16 {
                let wide = u128::from(next()) << 64 | u128::from(next());
                exponents.push(wide >> (128 - bits));
            }
        }
        let powers: Vec<Gf> = exponents.iter().map(|&e| power(e)).collect();
        for (&exponent, &expected) in exponents.iter().zip(&powers) {
            assert_eq!(comb.pow(exponent), expected, "full, {exponent:#x}");
            assert_eq!(comb.pow_below_2_112(exponent), expected, "short, {exponent:#x}");
        }
        // A modulus of at most 112 bits selects the short product, a larger
        // one the full product; here the exponents are not all below either.
        for q in [(1u128 << 61) - 1, (1 << 112) - 1, 1 << 112, u128::MAX] {
            assert_eq!(row_images(&comb, &exponents, q), powers, "q {q:#x}");
        }
    }

    #[test]
    fn digit_folds_match_the_bit_walk() {
        use super::{Shape, fold_column, fold_columns, fold_columns_digits};
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Tiny geometries straight into the digit passes, then the
        // protocol's smallest shapes through the entry point.
        for (log_rows, log_cols) in [(6usize, 0usize), (6, 3), (7, 1), (9, 4), (10, 8), (14, 8), (15, 7)] {
            let rows: Vec<Vec<u64>> = (0..1 << log_cols)
                .map(|_| (0..(1usize << log_rows) / 64).map(|_| next()).collect())
                .collect();
            let exponents: Vec<u128> = (0..1 << log_rows)
                .map(|_| (u128::from(next()) << 36) ^ u128::from(next()))
                .collect();
            let want: Vec<u128> = rows.iter().map(|row| fold_column(row, &exponents)).collect();
            let words = (1usize << log_rows) / 64;
            assert_eq!(fold_columns_digits::<4>(&rows, &exponents, words, 1 << log_cols), want, "t {log_rows} s {log_cols}");
            assert_eq!(fold_columns_digits::<8>(&rows, &exponents, words, 1 << log_cols), want, "t {log_rows} s {log_cols}");
            if let Ok(shape) = Shape::new(log_rows, log_cols) {
                assert_eq!(fold_columns(&shape, &rows, &exponents), want, "t {log_rows} s {log_cols}");
            }
        }
    }

    #[test]
    fn wide_reconstruction_matches_the_bigint_reference() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut wide = || (u128::from(next()) << 64) | u128::from(next());
        for q in [(1u128 << 100) - 15, (1u128 << 114) - 11, u128::MAX - 158, 3, 1u128 << 127] {
            for len in [0usize, 1, 2, 17, 256] {
                let weights: Vec<u128> = (0..len).map(|_| wide() % q).collect();
                let folds: Vec<u128> = (0..len).map(|_| wide()).collect();
                assert_eq!(weighted_sum_mod(&weights, &folds, q), reference(&weights, &folds, q), "q {q} len {len}");
                // Unreduced weights too: the product still fits 256 bits.
                let raw: Vec<u128> = (0..len).map(|_| wide()).collect();
                assert_eq!(weighted_sum_mod(&raw, &folds, q), reference(&raw, &folds, q), "raw q {q} len {len}");
            }
            // The largest products, enough of them to carry into the top limb.
            let top = vec![u128::MAX; 1000];
            assert_eq!(weighted_sum_mod(&top, &top, q), reference(&top, &top, q), "top q {q}");
        }
    }
}
