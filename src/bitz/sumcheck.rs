//! Their `pcs::sumcheck`: the degree-2 sumcheck reducing a factored
//! inner-product claim over the committed bits to one MLE claim. Rounds
//! bind the lowest remaining coordinate (rows before columns) and send the
//! coefficients `[a0, a1, a2]`; the terminal message is the witness
//! evaluation. The prover runs it on the two small tables the bilinear
//! structure gives (see [`prove`]); the verifier replays it their way.

#[cfg(feature = "parallel")]
use rayon::prelude::*;
use std::borrow::Cow;

use super::params::{LinearClaimGf, SumClaimGf};
use super::pcs::{ProveError, VerifyError};
use super::transcript::{ProverState, VerifierState};
use crate::cfg_into_iter;
use crate::ligerito::{byte_table_sum, xi_combined_rows, xi_combined_rows_packed};
use crate::utils::parallel::{wide_from, wide_if};

use crate::pcs::IntegerMatrixLayout;
use crate::poly::utils::build_eq_x_r_vec;
use crate::utils::wide_mul::WideMulAcc;
use field::Gf128 as Gf;

/// A sumcheck round of at least this many pairs splits its sums and its
/// folds across the pool; a smaller one, and every round on a one-thread
/// pool, runs inline and folds in place. Measured on an Apple M5 Pro (6
/// performance + 12 slower cores): the 16 rounds over a `2^16`-entry table
/// take 134 µs on the six performance cores with this gate, 140 to 146 µs
/// with `2^12` or `2^13` pairs and 176 µs all inline; those over a
/// `2^14`-entry table take 45 µs inline against 57 µs split from `2^12`
/// pairs; on one thread inline rounds take 176 µs at `2^16` entries
/// against 236 µs for the chunked ones. A wrong value costs speed only.
#[cfg(feature = "parallel")]
const PARALLEL_MIN_PAIRS: usize = 1 << 14;

/// Pairs per task of a round that is split across the pool. Not swept (the
/// split rounds measured at `PARALLEL_MIN_PAIRS` use it); a wrong value
/// costs speed only.
const ROUND_CHUNK_PAIRS: usize = 1 << 12;

/// Whether a round of `pairs` pairs is split across the pool.
fn splits(pairs: usize) -> bool {
    #[cfg(feature = "parallel")]
    {
        pairs >= PARALLEL_MIN_PAIRS && rayon::current_num_threads() > 1
    }
    #[cfg(not(feature = "parallel"))]
    {
        let _ = pairs;
        false
    }
}

/// A pending evaluation claim over the original committed bit polynomial.
pub(crate) struct MleClaim {
    /// Row coordinates before column coordinates, low-bit-first.
    pub(crate) point: Vec<Gf>,
    /// The witness MLE evaluation at `point`.
    pub(crate) target: Gf,
}

/// `Σ_b eq(b, point)·bit(c, b)` for every column `c`: the witness after its
/// row coordinates are bound to `point` (low-bit-first). The eq weight
/// factors over the coordinates, `eq(b, point) = eq(b mod 64, point[..6]) ·
/// eq(b div 64, point[6..])`, so a column's sum is `Σ_w eq_hi[w] · Σ_{j set
/// in word w} eq_lo[j]`: the inner sums come out of one 32 KB byte table
/// over `eq_lo` (eight lookups per word, [`byte_table_sum`]), the outer one
/// is a multiply per word. Exact: the same field products regrouped.
fn fold_rows_point(rows: &[Vec<u64>], point: &[Gf]) -> Vec<Gf> {
    const LOW: usize = 6;
    if point.len() < LOW {
        let eq = if point.is_empty() {
            vec![Gf::one()]
        } else {
            build_eq_x_r_vec(point, &()).expect("non-empty row point")
        };
        return fold_rows_eq(rows, &eq);
    }
    let eq_lo = build_eq_x_r_vec(&point[..LOW], &()).expect("six coordinates");
    let eq_hi = if point.len() == LOW {
        vec![Gf::one()]
    } else {
        build_eq_x_r_vec(&point[LOW..], &()).expect("high coordinates")
    };
    // table[256·pos + byte] = Σ_{bits b of byte} eq_lo[8·pos + b], one
    // fixed-length table so that the eight lookups of a word carry no
    // bounds checks.
    let mut table = vec![Gf::zero(); 8 << 8];
    for (pos, tb) in table.chunks_exact_mut(256).enumerate() {
        for byte in 1..256usize {
            tb[byte] = tb[byte & (byte - 1)] + eq_lo[(pos << 3) | byte.trailing_zeros() as usize];
        }
    }
    let table: &[Gf; 8 << 8] = table.as_slice().try_into().expect("eight byte tables");
    cfg_into_iter!(rows, 16)
        .map(|row| {
            debug_assert_eq!(row.len(), eq_hi.len());
            let zero = Gf::zero();
            let mut acc = <Gf as WideMulAcc>::wide_zero(&zero);
            for (&word, &weight) in row.iter().zip(&eq_hi) {
                let inner = byte_table_sum(table, word);
                <Gf as WideMulAcc>::wide_add_assign(
                    &mut acc,
                    &<Gf as WideMulAcc>::mul_wide(&weight, &inner),
                );
            }
            <Gf as WideMulAcc>::from_wide(acc)
        })
        .collect()
}

/// One `Gf` per committed bit, bit `column * rows + row`, from the
/// per-column rows (64 bits per word, low bit first).
/// `Σ_b eq[b]·bit(c, b)` for every column `c`: the witness after its row
/// coordinates are bound to the point `eq` tabulates. A nibble table over
/// `eq` turns the per-bit adds into one table add per set nibble.
fn fold_rows_eq(rows: &[Vec<u64>], eq: &[Gf]) -> Vec<Gf> {
    let row_len = eq.len();
    // 2^t · 64 B of tables; past 2^22 rows fall back to per-bit adds.
    if row_len <= 1 << 22 {
        let groups = row_len / 4;
        let table: Vec<[Gf; 16]> = cfg_into_iter!(0..groups, 1 << 10)
            .map(|g| {
                let mut t = [Gf::zero(); 16];
                for nib in 1..16usize {
                    t[nib] = t[nib & (nib - 1)] + eq[(g << 2) | nib.trailing_zeros() as usize];
                }
                t
            })
            .collect();
        cfg_into_iter!(rows, 16)
            .map(|row| {
                let mut acc = Gf::zero();
                for (wi, &word) in row.iter().enumerate() {
                    let mut x = word;
                    let mut nib = 0usize;
                    while x != 0 {
                        let n = (x & 0xF) as usize;
                        if n != 0 {
                            acc += table[(wi << 4) | nib][n];
                        }
                        x >>= 4;
                        nib += 1;
                    }
                }
                acc
            })
            .collect()
    } else {
        cfg_into_iter!(rows, 16)
            .map(|row| {
                let mut acc = Gf::zero();
                for (wi, &word) in row.iter().enumerate() {
                    let mut x = word;
                    while x != 0 {
                        acc += eq[(wi << 6) | x.trailing_zeros() as usize];
                        x &= x - 1;
                    }
                }
                acc
            })
            .collect()
    }
}

/// Their `prove`, computed through the bilinear structure of the claim.
///
/// The weight of bit `(b, c)` is `row_weights[b]·column_weights[c]`, and
/// the rounds bind the row coordinates first. While a round binds a row
/// coordinate the column coordinates are only summed over, so its
/// polynomial is that of the `2^t`-entry table `M̃[b] = Σ_c w2[c]·bit(c, b)`
/// against `row_weights` alone; once the rows are bound the remaining
/// rounds run on the `2^s`-entry table `M'[c] = Σ_b eq(b, r_b)·bit(c, b)`
/// against `w1(r_b)·column_weights`. Every coefficient is the one the dense
/// pass over `2^m` bits produces — the two sums are the same field sum
/// regrouped — so the messages are byte-identical, without a 16-byte-per-bit
/// witness.
pub(crate) fn prove(
    claim: &LinearClaimGf,
    rows_bits: &[Vec<u64>],
    packed_cols: &[Vec<u64>],
    transcript: &mut ProverState,
) -> Result<MleClaim, ProveError> {
    let w1 = claim.row_weights();
    let w2 = claim.column_weights();
    if rows_bits.len() != w2.len() || rows_bits.iter().any(|row| row.len() * 64 != w1.len()) {
        return Err(ProveError::PackedWitnessLengthMismatch);
    }
    let layout = IntegerMatrixLayout {
        row_vars: w1.len().ilog2() as usize,
        col_vars: w2.len().ilog2() as usize,
    };
    let mut target = claim.target();
    let mut point = Vec::with_capacity(layout.row_vars + layout.col_vars);

    // Rows: the column-combined table against the row weights.
    let started = std::time::Instant::now();
    let passes_wide = layout.row_vars + layout.col_vars >= wide_from::PASS_BITS;
    let combine_wide = layout.row_vars + layout.col_vars >= wide_from::COMBINE_BITS;
    let mut combined = wide_if(combine_wide, || {
        if packed_cols.is_empty() {
            xi_combined_rows(&layout, rows_bits, w2)
        } else {
            xi_combined_rows_packed(&layout, packed_cols, w2)
        }
    });
    super::trace("    sc combine cols", started);
    let started = std::time::Instant::now();
    let mut rows = Cow::Borrowed(w1);
    while combined.len() > 1 {
        let coefficients = round_polynomial(&combined, &rows);
        // In characteristic two, g(0) + g(1) = a1 + a2.
        if coefficients[1] + coefficients[2] != target {
            return Err(ProveError::InvalidClaim);
        }
        transcript.prover_message(&coefficients);
        let challenge = transcript.native_scalar(super::grinding::Stage::BinaryRound);
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
        fold(&mut combined, challenge);
        fold_weights(&mut rows, challenge);
    }

    super::trace("    sc row rounds", started);

    // Columns: the row-folded table against `w1(r_b)·column_weights`.
    let started = std::time::Instant::now();
    let folded = wide_if(passes_wide, || fold_rows_point(rows_bits, &point));
    super::trace("    sc fold rows", started);
    let row_scalar = rows[0];
    let columns = w2.iter().map(|&w| row_scalar * w).collect();
    prove_columns(folded, columns, target, point, transcript)
}

/// Factored LSB-first equality table: splits `point` into low (`mid = k/2`)
/// and high (`k - mid`) halves so both tables fit in L1 cache and MLE
/// evaluations stream `values` read-only with unreduced `Gf128Product` sums.
pub(crate) struct SplitEq {
    pub(crate) lo: Vec<Gf>,
    pub(crate) hi: Vec<Gf>,
}

impl SplitEq {
    pub(crate) fn new(point: &[Gf]) -> Self {
        let mid = point.len() / 2;
        Self {
            lo: eq_table_serial(&point[..mid]),
            hi: eq_table_serial(&point[mid..]),
        }
    }

    pub(crate) fn eval(&self, values: &[Gf]) -> Gf {
        use field::Gf128Product;
        let lo_len = self.lo.len();
        assert_eq!(values.len(), lo_len * self.hi.len());
        let eval_chunk = |hi: usize, chunk: &[Gf]| -> Gf {
            let mut acc = Gf128Product::zero();
            for (&v, &w) in chunk.iter().zip(&self.lo) {
                acc ^= v.mul_unreduced(w);
            }
            acc.reduce() * self.hi[hi]
        };
        #[cfg(feature = "parallel")]
        if values.len() >= (1 << 14) && self.hi.len() >= 2 && rayon::current_num_threads() > 1 {
            return values
                .par_chunks_exact(lo_len)
                .enumerate()
                .map(|(hi, chunk)| eval_chunk(hi, chunk))
                .reduce(Gf::zero, |a, b| a + b);
        }
        let mut sum = Gf::zero();
        for (hi, chunk) in values.chunks_exact(lo_len).enumerate() {
            sum += eval_chunk(hi, chunk);
        }
        sum
    }
}

/// Serial LSB-first equality table (for small half-points that stay in L1).
fn eq_table_serial(point: &[Gf]) -> Vec<Gf> {
    let mut table = vec![Gf::zero(); 1usize << point.len()];
    table[0] = Gf::one();
    for (i, &ri) in point.iter().enumerate() {
        let half = 1usize << i;
        let (lo, hi) = table.split_at_mut(half);
        for (l, h) in lo.iter_mut().zip(&mut hi[..half]) {
            let one_child = *l * ri;
            *l = *l - one_child;
            *h = one_child;
        }
    }
    table
}

/// Fast read-only LSB-first MLE evaluation over `GF(2^128)` with zero `O(2^k)`
/// allocations.
pub(crate) fn mle_eval_gf(values: &[Gf], point: &[Gf]) -> Gf {
    assert_eq!(values.len(), 1usize << point.len());
    if values.len() <= 8 {
        let eq = eq_table_serial(point);
        let mut acc = field::Gf128Product::zero();
        for (&v, &w) in values.iter().zip(&eq) {
            acc ^= v.mul_unreduced(w);
        }
        return acc.reduce();
    }
    SplitEq::new(point).eval(values)
}

pub(crate) fn verify(
    claim: &LinearClaimGf,
    transcript: &mut VerifierState<'_>,
) -> Result<MleClaim, VerifyError> {
    let row_vars = claim.row_weights().len().ilog2() as usize;
    let col_vars = claim.column_weights().len().ilog2() as usize;
    let rounds = row_vars + col_vars;
    let mut point = Vec::with_capacity(rounds);
    let mut target = claim.target();
    for _ in 0..rounds {
        let coefficients = transcript
            .prover_message::<[Gf; 3]>()
            .map_err(|_| VerifyError::MalformedProof)?;
        if coefficients[1] + coefficients[2] != target {
            return Err(VerifyError::VerificationFailed);
        }
        let challenge = transcript
            .native_scalar(super::grinding::Stage::BinaryRound)
            .map_err(|_| VerifyError::MalformedProof)?;
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
    }
    let evaluation = transcript
        .prover_message::<Gf>()
        .map_err(|_| VerifyError::MalformedProof)?;
    let row_val = mle_eval_gf(claim.row_weights(), &point[..row_vars]);
    let col_val = mle_eval_gf(claim.column_weights(), &point[row_vars..]);
    if target != evaluation * row_val * col_val {
        return Err(VerifyError::VerificationFailed);
    }
    Ok(MleClaim {
        point,
        target: evaluation,
    })
}

/// [`prove`] for a sum of factored claims: the row rounds run one
/// column-combined table per term against that term's row weights and send
/// the summed round polynomials; once the rows are bound every term is the
/// scalar `w1_k(r_b)`, so the column rounds run the one row-folded table
/// against `Σ_k w1_k(r_b)·cols_k`, exactly the single-term column rounds.
pub(crate) fn prove_sum(
    claim: &SumClaimGf,
    rows_bits: &[Vec<u64>],
    packed_cols: &[Vec<u64>],
    transcript: &mut ProverState,
) -> Result<MleClaim, ProveError> {
    let terms = claim.terms();
    let (n_rows, n_cols) = (claim.rows(), claim.columns());
    if rows_bits.len() != n_cols || rows_bits.iter().any(|row| row.len() * 64 != n_rows) {
        return Err(ProveError::PackedWitnessLengthMismatch);
    }
    let layout = IntegerMatrixLayout {
        row_vars: n_rows.ilog2() as usize,
        col_vars: n_cols.ilog2() as usize,
    };
    let mut target = claim.target();
    let mut point = Vec::with_capacity(layout.row_vars + layout.col_vars);

    let started = std::time::Instant::now();
    let mut combined: Vec<Vec<Gf>> = terms
        .iter()
        .map(|(_, w2)| {
            if packed_cols.is_empty() {
                xi_combined_rows(&layout, rows_bits, w2)
            } else {
                xi_combined_rows_packed(&layout, packed_cols, w2)
            }
        })
        .collect();
    super::trace("    sc combine cols (sum)", started);
    let started = std::time::Instant::now();
    let mut rows: Vec<Vec<Gf>> = terms.iter().map(|(w1, _)| w1.clone()).collect();
    while combined[0].len() > 1 {
        let mut coefficients = [Gf::zero(); 3];
        for (table, weights) in combined.iter().zip(&rows) {
            let part = round_polynomial(table, weights);
            for (sum, value) in coefficients.iter_mut().zip(part) {
                *sum += value;
            }
        }
        if coefficients[1] + coefficients[2] != target {
            return Err(ProveError::InvalidClaim);
        }
        transcript.prover_message(&coefficients);
        let challenge = transcript.native_scalar(super::grinding::Stage::BinaryRound);
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
        for table in &mut combined {
            fold(table, challenge);
        }
        for weights in &mut rows {
            fold(weights, challenge);
        }
    }
    super::trace("    sc row rounds (sum)", started);

    let started = std::time::Instant::now();
    let folded = fold_rows_point(rows_bits, &point);
    super::trace("    sc fold rows", started);
    let columns = merged_columns(terms, &rows);
    prove_columns(folded, columns, target, point, transcript)
}

/// `Σ_k w1_k(r_b)·cols_k`: the column weights once every term's row weights
/// are folded to the scalar `w1_k(r_b)`.
fn merged_columns(terms: &[(Vec<Gf>, Vec<Gf>)], bound_rows: &[Vec<Gf>]) -> Vec<Gf> {
    let mut columns = vec![Gf::zero(); terms[0].1.len()];
    for ((_, w2), bound) in terms.iter().zip(bound_rows) {
        let scalar = bound[0];
        for (sum, &weight) in columns.iter_mut().zip(w2) {
            *sum += scalar * weight;
        }
    }
    columns
}

/// [`verify`] for a factored claim whose row weights the verifier only
/// evaluates at the row challenges (`row_weight_at`, called once after the
/// last round) and whose column weights are `eq(col_point, ·)`, evaluated in
/// `O(col_point.len())`: the messages and the final check are [`verify`]'s,
/// without the `2^t + 2^s` weight tables.
pub(crate) fn verify_deferred(
    row_vars: usize,
    col_point: &[Gf],
    target: Gf,
    row_weight_at: impl FnOnce(&[Gf]) -> Gf,
    transcript: &mut VerifierState<'_>,
) -> Result<MleClaim, VerifyError> {
    let rounds = row_vars + col_point.len();
    let mut point = Vec::with_capacity(rounds);
    let mut target = target;
    for _ in 0..rounds {
        let coefficients = transcript
            .prover_message::<[Gf; 3]>()
            .map_err(|_| VerifyError::MalformedProof)?;
        if coefficients[1] + coefficients[2] != target {
            return Err(VerifyError::VerificationFailed);
        }
        let challenge = transcript
            .native_scalar(super::grinding::Stage::BinaryRound)
            .map_err(|_| VerifyError::MalformedProof)?;
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
    }
    let evaluation = transcript
        .prover_message::<Gf>()
        .map_err(|_| VerifyError::MalformedProof)?;
    let rows = row_weight_at(&point[..row_vars]);
    let columns = col_point
        .iter()
        .zip(&point[row_vars..])
        .fold(Gf::one(), |acc, (&z, &r)| acc * super::eq_factor(r, z));
    if target != evaluation * rows * columns {
        return Err(VerifyError::VerificationFailed);
    }
    Ok(MleClaim {
        point,
        target: evaluation,
    })
}

pub(crate) fn verify_sum(
    claim: &SumClaimGf,
    transcript: &mut VerifierState<'_>,
) -> Result<MleClaim, VerifyError> {
    let terms = claim.terms();
    let row_rounds = claim.rows().ilog2() as usize;
    let col_rounds = claim.columns().ilog2() as usize;
    let mut point = Vec::with_capacity(row_rounds + col_rounds);
    let mut target = claim.target();
    for _ in 0..row_rounds + col_rounds {
        let coefficients = transcript
            .prover_message::<[Gf; 3]>()
            .map_err(|_| VerifyError::MalformedProof)?;
        if coefficients[1] + coefficients[2] != target {
            return Err(VerifyError::VerificationFailed);
        }
        let challenge = transcript
            .native_scalar(super::grinding::Stage::BinaryRound)
            .map_err(|_| VerifyError::MalformedProof)?;
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
    }
    let evaluation = transcript
        .prover_message::<Gf>()
        .map_err(|_| VerifyError::MalformedProof)?;
    let row_eq = SplitEq::new(&point[..row_rounds]);
    let col_eq = SplitEq::new(&point[row_rounds..]);
    let combined = terms
        .iter()
        .fold(Gf::zero(), |acc, (w1, w2)| acc + row_eq.eval(w1) * col_eq.eval(w2));
    if target != evaluation * combined {
        return Err(VerifyError::VerificationFailed);
    }
    Ok(MleClaim {
        point,
        target: evaluation,
    })
}

/// Completes the sumcheck after the row coordinates are bound.
fn prove_columns(
    mut folded: Vec<Gf>,
    mut columns: Vec<Gf>,
    mut target: Gf,
    mut point: Vec<Gf>,
    transcript: &mut ProverState,
) -> Result<MleClaim, ProveError> {
    while folded.len() > 1 {
        let coefficients = round_polynomial(&folded, &columns);
        if coefficients[1] + coefficients[2] != target {
            return Err(ProveError::InvalidClaim);
        }
        transcript.prover_message(&coefficients);
        let challenge = transcript.native_scalar(super::grinding::Stage::BinaryRound);
        target = evaluate_round(coefficients, challenge);
        point.push(challenge);
        fold(&mut folded, challenge);
        fold(&mut columns, challenge);
    }

    let evaluation = folded[0];
    if target != evaluation * columns[0] {
        return Err(ProveError::InvalidClaim);
    }
    transcript.prover_message(&evaluation);
    Ok(MleClaim {
        point,
        target: evaluation,
    })
}

/// The coefficients `[a0, a1, a2]` of the round polynomial over pairs
/// `(2k, 2k+1)` of `witness` against the per-element `weights`, computed
/// their way (`a1 = Σ(w0·M0 + w1·M1) + a0 + a2` in characteristic two).
fn round_polynomial(witness: &[Gf], weights: &[Gf]) -> [Gf; 3] {
    let pairs = witness.len() / 2;
    let [at_zero, at_one, quadratic] = if !splits(pairs) {
        pair_sums(witness, weights)
    } else {
        let chunks = pairs.div_ceil(ROUND_CHUNK_PAIRS);
        let partials: Vec<[Gf; 3]> = cfg_into_iter!(0..chunks)
            .map(|chunk| {
                let start = 2 * chunk * ROUND_CHUNK_PAIRS;
                let end = (start + 2 * ROUND_CHUNK_PAIRS).min(2 * pairs);
                pair_sums(&witness[start..end], &weights[start..end])
            })
            .collect();
        partials
            .into_iter()
            .fold([Gf::zero(); 3], |[a, b, c], [x, y, z]| {
                [a + x, b + y, c + z]
            })
    };
    [at_zero, at_zero + at_one + quadratic, quadratic]
}

/// `[Σ m0·w0, Σ m1·w1, Σ (m0 + m1)·(w0 + w1)]` over the pairs
/// `(m0, m1)`, `(w0, w1)` of `witness` and `weights`, each sum reduced
/// once.
fn pair_sums(witness: &[Gf], weights: &[Gf]) -> [Gf; 3] {
    debug_assert_eq!(witness.len(), weights.len());
    let zero = Gf::zero();
    let mut at_zero = <Gf as WideMulAcc>::wide_zero(&zero);
    let mut at_one = <Gf as WideMulAcc>::wide_zero(&zero);
    let mut quadratic = <Gf as WideMulAcc>::wide_zero(&zero);
    for (m, w) in witness.chunks_exact(2).zip(weights.chunks_exact(2)) {
        let (m0, m1) = (m[0], m[1]);
        let (w0, w1) = (w[0], w[1]);
        <Gf as WideMulAcc>::wide_add_assign(&mut at_zero, &<Gf as WideMulAcc>::mul_wide(&m0, &w0));
        <Gf as WideMulAcc>::wide_add_assign(&mut at_one, &<Gf as WideMulAcc>::mul_wide(&m1, &w1));
        <Gf as WideMulAcc>::wide_add_assign(
            &mut quadratic,
            &<Gf as WideMulAcc>::mul_wide(&(m0 + m1), &(w0 + w1)),
        );
    }
    [
        <Gf as WideMulAcc>::from_wide(at_zero),
        <Gf as WideMulAcc>::from_wide(at_one),
        <Gf as WideMulAcc>::from_wide(quadratic),
    ]
}

fn evaluate_round([constant, linear, quadratic]: [Gf; 3], challenge: Gf) -> Gf {
    constant + challenge * (linear + challenge * quadratic)
}

/// Fixes the lowest remaining coordinate: `v'[i] = v[2i] + r·(v[2i] + v[2i+1])`.
/// A round that is not split across the pool folds in place (entry `i` is
/// written after entries `2i` and `2i + 1` are read), a split one into a
/// new vector.
fn fold(values: &mut Vec<Gf>, challenge: Gf) {
    let len = values.len() / 2;
    if splits(len) {
        *values = folded(values, challenge);
        return;
    }
    if !<Gf as WideMulAcc>::eqf_fold_in_place(values, &challenge, len) {
        for index in 0..len {
            let zero = values[2 * index];
            let one = values[2 * index + 1];
            values[index] = zero + challenge * (zero + one);
        }
    }
    values.truncate(len);
}

/// [`fold`] into a new vector, leaving `values` as it is.
fn folded(values: &[Gf], challenge: Gf) -> Vec<Gf> {
    let fold_pair = |index: usize| {
        let zero = values[2 * index];
        let one = values[2 * index + 1];
        zero + challenge * (zero + one)
    };
    let len = values.len() / 2;
    if splits(len) {
        return cfg_into_iter!(0..len, ROUND_CHUNK_PAIRS)
            .map(fold_pair)
            .collect();
    }
    (0..len).map(fold_pair).collect()
}

/// [`fold`] for weights that start out borrowed from the claim: the first
/// fold reads the claim's table into a new half-length one, so the table
/// is never copied whole.
fn fold_weights(values: &mut Cow<'_, [Gf]>, challenge: Gf) {
    match *values {
        Cow::Borrowed(table) => *values = Cow::Owned(folded(table, challenge)),
        Cow::Owned(ref mut table) => fold(table, challenge),
    }
}

#[cfg(test)]
mod sum_tests {
    use super::*;
    use crate::bitz::params::{LinearClaimGf, Shape, SumClaimGf};
    use crate::bitz::{build_kernel_prover, build_kernel_verifier};

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn random_gf(state: &mut u64) -> Gf {
        Gf::new(xorshift(state), xorshift(state))
    }

    /// `Σ_k Σ_{b,c} rows_k[b]·cols_k[c]·bit(b, c)` over the bits.
    fn dense_target(rows_bits: &[Vec<u64>], terms: &[(Vec<Gf>, Vec<Gf>)]) -> Gf {
        let mut total = Gf::zero();
        for (c, column) in rows_bits.iter().enumerate() {
            for (word_index, &word) in column.iter().enumerate() {
                let mut bits = word;
                while bits != 0 {
                    let b = word_index * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    for (rows, cols) in terms {
                        total += rows[b] * cols[c];
                    }
                }
            }
        }
        total
    }

    fn grid(state: &mut u64, shape: &Shape) -> Vec<Vec<u64>> {
        (0..shape.columns())
            .map(|_| (0..shape.rows() / 64).map(|_| xorshift(state)).collect())
            .collect()
    }

    fn terms(state: &mut u64, shape: &Shape, count: usize) -> Vec<(Vec<Gf>, Vec<Gf>)> {
        (0..count)
            .map(|_| {
                (
                    (0..shape.rows()).map(|_| random_gf(state)).collect(),
                    (0..shape.columns()).map(|_| random_gf(state)).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn a_sum_of_tensors_reduces_to_the_witness_evaluation() {
        let shape = Shape::new(8, 5).unwrap();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let rows_bits = grid(&mut state, &shape);
        let terms = terms(&mut state, &shape, 3);
        let target = dense_target(&rows_bits, &terms);
        let claim = SumClaimGf::from_shape(&shape, terms, target, b"sum-test".to_vec()).unwrap();
        let mut prover = build_kernel_prover(b"sum-test/v1", b"instance");
        let reduced = prove_sum(&claim, &rows_bits, &[], &mut prover).unwrap();
        let proof = prover.finish();
        let mut verifier = build_kernel_verifier(b"sum-test/v1", b"instance", &proof);
        let checked = verify_sum(&claim, &mut verifier).unwrap();
        assert_eq!(reduced.point, checked.point);
        assert_eq!(reduced.target, checked.target);
        // The reduced value is the witness MLE at the point: the dense sum of
        // eq weights over the set bits.
        let eq = crate::poly::utils::build_eq_x_r_vec(&reduced.point, &()).unwrap();
        let mut evaluation = Gf::zero();
        for (c, column) in rows_bits.iter().enumerate() {
            for (word_index, &word) in column.iter().enumerate() {
                let mut bits = word;
                while bits != 0 {
                    let b = word_index * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    evaluation += eq[c * shape.rows() + b];
                }
            }
        }
        assert_eq!(reduced.target, evaluation);
        // A wrong target is caught by the prover's own consistency check.
        let wrong = SumClaimGf::from_shape(
            &shape,
            claim.terms().to_vec(),
            target + Gf::one(),
            Vec::new(),
        )
        .unwrap();
        let mut prover = build_kernel_prover(b"sum-test/v1", b"instance");
        assert!(prove_sum(&wrong, &rows_bits, &[], &mut prover).is_err());
    }

    #[test]
    fn one_term_matches_the_single_claim_messages() {
        for (row_vars, col_vars) in [(7, 0), (7, 6), (8, 7)] {
            let shape = Shape::new(row_vars, col_vars).unwrap();
            let mut state = 0x2545_f491_4f6c_dd1du64;
            let rows_bits = grid(&mut state, &shape);
            let mut terms = terms(&mut state, &shape, 1);
            let (rows, cols) = terms.pop().unwrap();
            let target = dense_target(&rows_bits, &[(rows.clone(), cols.clone())]);
            let single = LinearClaimGf::from_shape(&shape, rows.clone(), cols.clone(), target).unwrap();
            let sum = SumClaimGf::from_shape(&shape, vec![(rows, cols)], target, Vec::new()).unwrap();
            let mut a = build_kernel_prover(b"sum-test/v1", b"one");
            let reduced_single = prove(&single, &rows_bits, &[], &mut a).unwrap();
            let mut b = build_kernel_prover(b"sum-test/v1", b"one");
            let reduced_sum = prove_sum(&sum, &rows_bits, &[], &mut b).unwrap();
            assert_eq!(a.finish().narg_string, b.finish().narg_string);
            assert_eq!(reduced_single.point, reduced_sum.point);
            assert_eq!(reduced_single.target, reduced_sum.target);
        }
    }

    /// The round sums and the folds equal their definitions, inline and
    /// split across a pool, on both sides of `PARALLEL_MIN_PAIRS` and on
    /// pools of one, two and seven threads: `round_polynomial` against the
    /// sums of reduced products, `fold`, `folded` and both arms of
    /// `fold_weights` against `v[2i] + r·(v[2i] + v[2i+1])`.
    #[test]
    fn rounds_and_folds_match_the_definition_inline_and_split() {
        fn definition(values: &[Gf], challenge: Gf) -> Vec<Gf> {
            values
                .chunks_exact(2)
                .map(|pair| pair[0] + challenge * (pair[0] + pair[1]))
                .collect()
        }
        fn check(state: &mut u64) {
            for vars in [1usize, 2, 3, 13, 14, 15, 16] {
                let len = 1usize << vars;
                let witness: Vec<Gf> = (0..len).map(|_| random_gf(state)).collect();
                let weights: Vec<Gf> = (0..len).map(|_| random_gf(state)).collect();
                let challenge = random_gf(state);
                let [mut a0, mut a1, mut a2] = [Gf::zero(); 3];
                for (m, w) in witness.chunks_exact(2).zip(weights.chunks_exact(2)) {
                    a0 += m[0] * w[0];
                    a1 += m[1] * w[1];
                    a2 += (m[0] + m[1]) * (w[0] + w[1]);
                }
                assert_eq!(
                    round_polynomial(&witness, &weights),
                    [a0, a0 + a1 + a2, a2],
                    "vars={vars}"
                );
                let once = definition(&witness, challenge);
                let mut in_place = witness.clone();
                fold(&mut in_place, challenge);
                assert_eq!(in_place, once, "vars={vars}");
                assert_eq!(folded(&witness, challenge), once, "vars={vars}");
                let mut borrowed = Cow::Borrowed(&witness[..]);
                fold_weights(&mut borrowed, challenge);
                assert_eq!(&*borrowed, &once[..], "vars={vars}");
                if vars > 1 {
                    fold_weights(&mut borrowed, challenge);
                    assert_eq!(&*borrowed, &definition(&once, challenge)[..], "vars={vars}");
                }
            }
        }
        let mut state = 0x6a09_e667_f3bc_c908u64;
        check(&mut state);
        #[cfg(feature = "parallel")]
        for threads in [1usize, 2, 7] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("test pool");
            pool.install(|| check(&mut state));
        }
    }
}
