//! Witness lookups inside the BitZ protocol.
//!
//! A relation may declare a [`LookupSpec`]: `k` looked-up columns, each an
//! integer linear form of its assignment blocks at the same gate,
//!
//! ```text
//!   f_i(x) = Σ_j c_ij · z(code_j, x)          for every gate x,
//! ```
//!
//! and a public table `T`. The relation over the integers is "every
//! `f_i(x)` is an entry of `T`". The protocol proves it modulo the runtime
//! prime `q`, between the Spartan PIOP and bitification (direct discharge
//! only):
//!
//! 1. **Multiplicities.** The prover commits the integer multiplicities
//!    `μ(t)` with BitZ, after `q` was drawn, under the relation's opener
//!    selection, padded to the smallest committable size; the commitment and
//!    its Round 0 are bound.
//! 2. **LogUp-GKR** ([`crate::piop::lookup::logup`]) with a ground `β`. It
//!    leaves `f̃_i(ρ_x)` for every column and `μ̃(ρ_t)`.
//! 3. **Claim merge.** One quadratic sumcheck over the assignment reduces
//!    Spartan's terminal claim `s · z̃(r) = v` and the column claims (linear
//!    forms of `z̃(ρ_x, code)`) to one scaled claim `W̃(r'') · z̃(r'') = v''`
//!    that bitification and the relation's opening consume unchanged. Its
//!    weight is a sum of two tensors, so the selector variables are bound
//!    first, from per-block sums ([`prove_merge`]).
//! 4. **Multiplicity opening.** After the relation's opening, a second BitZ
//!    opening proves `μ̃(ρ_t)` modulo `q` against the multiplicity
//!    commitment.
//!
//! Every challenge of steps 2–3 sits behind the PIOP grinding boundary of
//! the relation's profile, exactly like Spartan's.

use field::{BatchMulAcc, MergeAccumulator, Reduce, RingOps};
use flock_core::pcs::commit::Commitment;

use crate::{
    bitz::{BitZProver, BitZVerifier, LinearClaim, Root, Shape, WINDOW, build_prover, build_verifier},
    ligerito_flock::{
        FlockCommitHint, LigeritoSelection, ProverOod, VerifierOod, bind_prover_ood,
        bind_verifier_ood,
    },
    pcs::IntegerMatrixLayout,
    piop::{
        lookup::{
            ExplicitTable, LogupProof, LookupError, LookupStatement, LookupTable, RangeTable,
            XorTable, beta_grinding_bits,
            gkr::{PARALLEL_PAIRS, accumulate, eq_table},
            multiplicities, prove_logup,
            verify_logup,
        },
        spartan::{
            SpartanField, absorb_field_elements, absorb_spartan_message,
            grinding::{ProverGrindingTranscript, VerifierGrindingTranscript},
            matrix::ScaledMleEvaluationClaim,
            profile::IopSecurityParams,
            squeeze_field,
        },
    },
    sumcheck::{SumcheckProof, UngrindedRoundBoundary, proof::eq_eval},
    transcript::traits::Transcript,
};

use super::{
    FieldConfig, ProtocolError, RelationSpec, SpartanBitzField,
    bitz_opener::{BitZLigerito, BitZOpener, BitZOpeningProof, fork_tag, modulus_u128},
    validate_commitment,
};

type F = SpartanBitzField;

const MULTIPLICITY_TAG: &[u8] = b"bitz/lookup/multiplicity-commitment/v1";
const MERGE_TAG: &[u8] = b"bitz/lookup/claim-merge/v1";
const LOOKUP_PIOP_GRINDING: &[u8] = b"bitz/lookup/grinding/piop/v1";
const MULTIPLICITY_SESSION: &[u8] = b"bitz/lookup/multiplicity-opening/v1";
/// The Ligerito selector accepts committed tensors of `2^20` bits and more.
const MIN_COMMITTED_LOG_BITS: usize = 20;

/// The tables a relation can declare.
#[derive(Clone, Debug)]
pub enum Table {
    Range(RangeTable),
    Xor(XorTable),
    Explicit(ExplicitTable),
}

impl LookupTable for Table {
    fn log_len(&self) -> usize {
        match self {
            Self::Range(t) => t.log_len(),
            Self::Xor(t) => t.log_len(),
            Self::Explicit(t) => t.log_len(),
        }
    }
    fn value_bits(&self) -> u32 {
        match self {
            Self::Range(t) => t.value_bits(),
            Self::Xor(t) => t.value_bits(),
            Self::Explicit(t) => t.value_bits(),
        }
    }
    fn value(&self, index: usize) -> u128 {
        match self {
            Self::Range(t) => t.value(index),
            Self::Xor(t) => t.value(index),
            Self::Explicit(t) => t.value(index),
        }
    }
    fn index_of(&self, value: u128) -> Option<usize> {
        match self {
            Self::Range(t) => t.index_of(value),
            Self::Xor(t) => t.index_of(value),
            Self::Explicit(t) => t.index_of(value),
        }
    }
    fn evaluate_mle<G: SpartanField>(&self, point: &[G], cfg: &G::Config) -> G {
        match self {
            Self::Range(t) => t.evaluate_mle(point, cfg),
            Self::Xor(t) => t.evaluate_mle(point, cfg),
            Self::Explicit(t) => t.evaluate_mle(point, cfg),
        }
    }
    fn label(&self) -> Vec<u8> {
        match self {
            Self::Range(t) => t.label(),
            Self::Xor(t) => t.label(),
            Self::Explicit(t) => t.label(),
        }
    }
}

/// One looked-up column: `Σ coefficient · z(block, x)` over the listed
/// variable blocks (block codes of the relation's [`super::BlockTable`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupColumn {
    pub terms: Vec<(usize, u128)>,
}

/// The lookups a relation's assignment must satisfy.
#[derive(Clone, Debug)]
pub struct LookupSpec {
    pub table: Table,
    pub columns: Vec<LookupColumn>,
}

impl LookupSpec {
    /// Checks the columns against the relation's block table and returns the
    /// bit bound of every column value (from the committed bit widths).
    fn value_bits<S: RelationSpec>(&self, spec: &S) -> Result<u32, ProtocolError> {
        if self.columns.is_empty() {
            return Err(ProtocolError::InvalidLookupSpec);
        }
        let table = spec.block_table();
        let widths: Vec<Option<usize>> = {
            let mut widths = vec![None; 1usize << table.selector_vars()];
            for (code, range) in table.variable_blocks() {
                widths[code] = Some(range.bit_count);
            }
            widths
        };
        let mut bits = 0u32;
        for column in &self.columns {
            if column.terms.is_empty() {
                return Err(ProtocolError::InvalidLookupSpec);
            }
            let mut max: u128 = 0;
            for &(code, coefficient) in &column.terms {
                let width = widths
                    .get(code)
                    .copied()
                    .flatten()
                    .ok_or(ProtocolError::InvalidLookupSpec)?;
                let block_max = if width >= 128 {
                    return Err(ProtocolError::InvalidLookupSpec);
                } else {
                    (1u128 << width) - 1
                };
                max = coefficient
                    .checked_mul(block_max)
                    .and_then(|term| max.checked_add(term))
                    .ok_or(ProtocolError::InvalidLookupSpec)?;
            }
            bits = bits.max(128 - max.leading_zeros());
        }
        Ok(bits)
    }

    fn statement<'t>(
        &'t self,
        gate_vars: usize,
        value_bits: u32,
        lambda: u32,
        modulus_bits: usize,
    ) -> LookupStatement<'t, Table> {
        let lookups = self.columns.len() << gate_vars;
        LookupStatement {
            table: &self.table,
            num_columns: self.columns.len(),
            column_vars: gate_vars,
            value_bits,
            beta_grinding_bits: beta_grinding_bits(
                lambda,
                lookups,
                1usize << self.table.log_len(),
                modulus_bits,
            ),
        }
    }

    /// The weight every block carries in `Σ_i γ^{i+1} f_i`.
    fn block_weights(&self, gamma: &F, selector_vars: usize, cfg: &FieldConfig) -> Vec<F> {
        let mut weights = vec![cfg.zero(); 1usize << selector_vars];
        let mut power = *gamma;
        for column in &self.columns {
            for &(code, coefficient) in &column.terms {
                let term = cfg.mul(&power, &F::from_with_cfg(coefficient, cfg));
                weights[code] = cfg.add(&weights[code], &term);
            }
            power = cfg.mul(&power, gamma);
        }
        weights
    }
}

/// Geometry of the multiplicity commitment: entry `t` occupies `2^slot_vars`
/// little-endian bit slots; the entry index is padded to `entry_vars`
/// coordinates (zero multiplicities) so the tensor reaches the committable
/// minimum. Cell `(b, c)` of bit `j` of entry `t`: `c` = the low `col_vars`
/// bits of `t`, `b = (j << high_vars) | (t >> col_vars)` (the slot-major
/// convention of the relations).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MultiplicityLayout {
    pub slot_vars: usize,
    pub table_vars: usize,
    pub entry_vars: usize,
    pub high_vars: usize,
    pub params: IntegerMatrixLayout,
}

impl MultiplicityLayout {
    /// For a table of `2^table_vars` entries and multiplicities at most
    /// `max_count`.
    pub fn new(table_vars: usize, max_count: u128) -> Result<Self, ProtocolError> {
        let bits = (128 - max_count.max(1).leading_zeros()) as usize;
        let slot_vars = bits.next_power_of_two().trailing_zeros() as usize;
        if slot_vars > 6 {
            return Err(ProtocolError::InvalidLookupSpec);
        }
        let entry_vars = table_vars.max(MIN_COMMITTED_LOG_BITS.saturating_sub(slot_vars));
        let log_bits = slot_vars + entry_vars;
        let row_vars = crate::bitz::params::reference_log_rows(log_bits)
            .max(7)
            .max(slot_vars)
            .min(log_bits);
        let col_vars = log_bits - row_vars;
        let params = IntegerMatrixLayout { row_vars, col_vars };
        Shape::new(row_vars, col_vars).map_err(|_| ProtocolError::InvalidBitzParameters)?;
        Ok(Self {
            slot_vars,
            table_vars,
            entry_vars,
            high_vars: entry_vars - col_vars,
            params,
        })
    }

    /// The committed bit rows of `multiplicities` (`rows[c]` is a bitset
    /// over `b`).
    pub fn bit_rows(&self, multiplicities: &[u64]) -> Vec<Vec<u64>> {
        let words = self.params.rows().div_ceil(64);
        let mut rows = vec![vec![0u64; words]; self.params.cols()];
        let low_mask = (1usize << self.params.col_vars) - 1;
        for (t, &count) in multiplicities.iter().enumerate() {
            let (c, high) = (t & low_mask, t >> self.params.col_vars);
            let mut bits = count;
            while bits != 0 {
                let j = bits.trailing_zeros() as usize;
                let b = (j << self.high_vars) | high;
                rows[c][b / 64] |= 1 << (b % 64);
                bits &= bits - 1;
            }
        }
        rows
    }

    /// Row and column weights whose functional is `μ̃(point)` (canonical
    /// residues modulo the field's prime).
    pub fn weights(&self, point: &[F], cfg: &FieldConfig) -> (Vec<u128>, Vec<u128>) {
        let mut padded = point.to_vec();
        padded.resize(self.entry_vars, cfg.zero());
        let (low, high) = padded.split_at(self.params.col_vars);
        let to_u128 = |value: &F| u128::from(cfg.to_integer(value));
        let columns = eq_table(low, cfg).iter().map(to_u128).collect();
        let high_eq = eq_table(high, cfg);
        let mut rows = vec![0u128; self.params.rows()];
        let two = F::from_with_cfg(2u64, cfg);
        let mut slot_weight = cfg.one();
        for j in 0..1usize << self.slot_vars {
            for (h, weight) in high_eq.iter().enumerate() {
                rows[(j << self.high_vars) | h] = to_u128(&cfg.mul(&slot_weight, weight));
            }
            slot_weight = cfg.mul(&slot_weight, &two);
        }
        (rows, columns)
    }

    fn absorb(&self, transcript: &mut impl Transcript, commitment: &Commitment, digest: &[u8; 32]) {
        let mut payload = Vec::new();
        for value in [
            self.slot_vars,
            self.table_vars,
            self.entry_vars,
            self.params.row_vars,
            self.params.col_vars,
        ] {
            payload.extend_from_slice(&(value as u64).to_le_bytes());
        }
        payload.extend_from_slice(&commitment.root);
        payload.extend_from_slice(digest);
        absorb_spartan_message(transcript, MULTIPLICITY_TAG, &payload);
    }
}

/// The lookup part of a proof.
#[derive(Clone, Debug)]
pub struct LookupProof {
    pub commitment: Commitment,
    pub logup: LogupProof<F>,
    pub merge: SumcheckProof<F, 3>,
    pub piop_nonces: Vec<u64>,
    pub opening: BitZOpeningProof,
}

impl LookupProof {
    /// Serialized size: field elements as 16 bytes, nonces as 8, the root,
    /// the opening's codec bytes.
    pub fn size_bytes(&self) -> usize {
        (self.logup.payload_elements() + 3 * self.merge.round_polynomials.len()) * 16
            + 8 * (1 + self.piop_nonces.len())
            + 32
            + self.opening.to_bytes().len()
    }
}

/// The prover's lookup state between the PIOP and the openings.
pub(crate) struct ProvedLookup {
    commitment: Commitment,
    logup: LogupProof<F>,
    merge: SumcheckProof<F, 3>,
    piop_nonces: Vec<u64>,
    layout: MultiplicityLayout,
    opener: BitZOpener,
    hint: FlockCommitHint,
    ood: ProverOod,
    point: Vec<F>,
    value: F,
}

/// The verifier's lookup state between the PIOP and the openings.
pub(crate) struct VerifiedLookup {
    layout: MultiplicityLayout,
    opener: BitZOpener,
    ood: VerifierOod,
    point: Vec<F>,
    value: F,
}

fn multiplicity_opener(
    layout: &MultiplicityLayout,
    security: &IopSecurityParams,
) -> Result<BitZOpener, ProtocolError> {
    let target = security.ligerito_target_bits;
    BitZOpener::new(
        layout.params,
        BitZLigerito::Selected(LigeritoSelection::for_target(target)),
        target,
    )
}

fn modulus_bits(prime: &FieldConfig) -> usize {
    prime.modulus_bits()
}

/// Steps 1–3 for the prover: commit the multiplicities, prove the lookup,
/// merge its column claims into the terminal claim.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prove_phase<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    spec: &S,
    lookup: &LookupSpec,
    security: &IopSecurityParams,
    grinding_bits: Option<u32>,
    witness: &S::Witness,
    prime: &FieldConfig,
    terminal: ScaledMleEvaluationClaim<F>,
) -> Result<(ScaledMleEvaluationClaim<F>, ProvedLookup), ProtocolError> {
    let _scope = tracing::info_span!("step3:lookup_prove").entered();
    let gate_vars = spec.gate_vars();
    let selector_vars = spec.block_table().selector_vars();
    let value_bits = lookup.value_bits(spec)?;
    let assignment = spec.lookup_assignment(witness)?;
    #[cfg(test)]
    let assignment = cheat::assignment().unwrap_or(assignment);
    if assignment.len() != 1usize << (gate_vars + selector_vars) {
        return Err(ProtocolError::InvalidLookupSpec);
    }
    let columns_scope = tracing::info_span!("step3:lookup_columns").entered();
    let columns: Vec<Vec<u128>> = lookup
        .columns
        .iter()
        .map(|column| {
            let value = |x: usize| {
                column.terms.iter().try_fold(0u128, |acc, &(code, coefficient)| {
                    coefficient
                        .checked_mul(assignment[(code << gate_vars) | x])
                        .and_then(|term| acc.checked_add(term))
                        .ok_or(ProtocolError::InvalidLookupSpec)
                })
            };
            #[cfg(feature = "parallel")]
            {
                use rayon::prelude::*;
                (0..1usize << gate_vars)
                    .into_par_iter()
                    .map(value)
                    .collect::<Result<Vec<_>, _>>()
            }
            #[cfg(not(feature = "parallel"))]
            (0..1usize << gate_vars).map(value).collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<_, _>>()?;
    drop(columns_scope);
    #[cfg(test)]
    let counts = if cheat::drops_off_table() {
        cheat::in_table_counts(&lookup.table, &columns)
    } else {
        multiplicities(&lookup.table, &columns)?
    };
    #[cfg(not(test))]
    let counts = multiplicities(&lookup.table, &columns)?;

    // Step 1: the multiplicity commitment and its Round 0.
    let layout = MultiplicityLayout::new(
        lookup.table.log_len(),
        (lookup.columns.len() as u128) << gate_vars,
    )?;
    let opener = multiplicity_opener(&layout, security)?;
    let hint = {
        let _scope = tracing::info_span!("step3:lookup_commit").entered();
        opener.commit(layout.bit_rows(&counts))?
    };
    layout.absorb(transcript, &hint.commitment, &opener.digest());
    let ood = bind_prover_ood(transcript, &hint, opener.standalone_ood());

    // Steps 2–3 under the PIOP grinding boundary.
    let statement = lookup.statement(gate_vars, value_bits, security.lambda, modulus_bits(prime));
    let (logup, claims, merge, merged, piop_nonces) = match grinding_bits {
        Some(bits) => {
            let mut grinder =
                ProverGrindingTranscript::<_>::new_in_domain(transcript, bits, LOOKUP_PIOP_GRINDING);
            let (logup, claims, merge, merged) = prove_logup_and_merge(
                &mut grinder,
                &statement,
                lookup,
                selector_vars,
                &columns,
                &counts,
                &assignment,
                prime,
                &terminal,
            )?;
            (logup, claims, merge, merged, grinder.finish())
        }
        None => {
            let (logup, claims, merge, merged) = prove_logup_and_merge(
                transcript,
                &statement,
                lookup,
                selector_vars,
                &columns,
                &counts,
                &assignment,
                prime,
                &terminal,
            )?;
            (logup, claims, merge, merged, Vec::new())
        }
    };

    Ok((
        merged,
        ProvedLookup {
            commitment: hint.commitment.clone(),
            logup,
            merge,
            piop_nonces,
            layout,
            opener,
            hint,
            ood,
            point: claims.multiplicity_point,
            value: claims.multiplicity_evaluation,
        },
    ))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn prove_logup_and_merge(
    transcript: &mut impl Transcript,
    statement: &LookupStatement<'_, Table>,
    lookup: &LookupSpec,
    selector_vars: usize,
    columns: &[Vec<u128>],
    counts: &[u64],
    assignment: &[u128],
    prime: &FieldConfig,
    terminal: &ScaledMleEvaluationClaim<F>,
) -> Result<
    (
        LogupProof<F>,
        crate::piop::lookup::LookupClaims<F>,
        SumcheckProof<F, 3>,
        ScaledMleEvaluationClaim<F>,
    ),
    ProtocolError,
> {
    let (logup, claims) = {
        let _scope = tracing::info_span!("step3:lookup_logup").entered();
        prove_logup::<F, Table>(transcript, statement, columns, counts, prime)?
    };

    // Step 3: merge.
    let _scope = tracing::info_span!("step3:lookup_merge").entered();
    absorb_spartan_message(transcript, MERGE_TAG, &[]);
    let gamma: F = squeeze_field(transcript, prime)?;
    let gate_vars = statement.column_vars;
    let block_weights = lookup.block_weights(&gamma, selector_vars, prime);
    let claim = merged_claim_value(terminal, &claims.column_evaluations, &gamma, prime);
    let (merge, point, final_claim) = prove_merge(
        transcript,
        terminal,
        &claims.column_point,
        &block_weights,
        assignment,
        selector_vars,
        claim,
        prime,
    )?;
    let scale = merged_weight(
        terminal,
        &claims.column_point,
        &block_weights,
        gate_vars,
        &point,
        prime,
    )?;
    Ok((
        logup,
        claims,
        merge,
        ScaledMleEvaluationClaim::new(point.into_boxed_slice(), scale, final_claim),
    ))
}

/// `v + Σ_i γ^{i+1} f̃_i(ρ_x)`.
fn merged_claim_value(
    terminal: &ScaledMleEvaluationClaim<F>,
    column_evaluations: &[F],
    gamma: &F,
    prime: &FieldConfig,
) -> F {
    let mut power = *gamma;
    let mut claim = *terminal.value();
    for evaluation in column_evaluations {
        claim = prime.add(&claim, &prime.mul(&power, evaluation));
        power = prime.mul(&power, gamma);
    }
    claim
}

/// `W̃(point) = s · eq(r, point) + eq(ρ_x, point_gate) · Σ_code w_code eq(code, point_sel)`.
fn merged_weight(
    terminal: &ScaledMleEvaluationClaim<F>,
    column_point: &[F],
    block_weights: &[F],
    gate_vars: usize,
    point: &[F],
    prime: &FieldConfig,
) -> Result<F, ProtocolError> {
    let spartan = prime.mul(terminal.scale(), &eq_eval(terminal.point(), point, prime)?);
    let (gate, selector) = point.split_at(gate_vars);
    let selector_eq = eq_table(selector, prime);
    let blocks = block_weights
        .iter()
        .zip(&selector_eq)
        .fold(prime.zero(), |acc, (w, e)| prime.add(&acc, &prime.mul(w, e)));
    let lookup = prime.mul(&eq_eval(column_point, gate, prime)?, &blocks);
    Ok(prime.add(&spartan, &lookup))
}

/// The delayed-reduction accumulator of field-by-integer products.
type IntAcc = <FieldConfig as BatchMulAcc<F, u128>>::Accumulator;

/// `(Σ_x left[x]·values[x], Σ_x right[x]·values[x])` over small integers.
fn integer_dots(values: &[u128], left: &[F], right: &[F], prime: &FieldConfig) -> [F; 2] {
    let zero = || [IntAcc::zero(), IntAcc::zero()];
    let add = |acc: &mut [IntAcc; 2], x: usize| {
        let value = values[x];
        if value != 0 {
            prime.mul_acc(&mut acc[0], &left[x], &value);
            prime.mul_acc(&mut acc[1], &right[x], &value);
        }
    };
    #[cfg(feature = "parallel")]
    if values.len() >= PARALLEL_PAIRS {
        use rayon::prelude::*;
        let sums = (0..values.len())
            .into_par_iter()
            .fold(zero, |mut acc, x| {
                add(&mut acc, x);
                acc
            })
            .reduce(zero, |mut a, b| {
                a[0].merge_assign(&b[0]);
                a[1].merge_assign(&b[1]);
                a
            });
        return sums.map(|acc| prime.reduce(acc));
    }
    let mut acc = zero();
    for x in 0..values.len() {
        add(&mut acc, x);
    }
    acc.map(|acc| prime.reduce(acc))
}

/// `out[x] = f(x)` for `x < len`, in parallel above [`PARALLEL_PAIRS`].
fn tabulate(len: usize, f: impl Fn(usize) -> F + Sync + Send) -> Vec<F> {
    #[cfg(feature = "parallel")]
    if len >= PARALLEL_PAIRS {
        use rayon::prelude::*;
        return (0..len).into_par_iter().map(f).collect();
    }
    (0..len).map(f).collect()
}

/// One round of a quadratic sumcheck of `Σ_y Σ_m a_m(y) b_m(y)` over the
/// lowest variable of the `(a_m, b_m)` tables: absorbs the round polynomial
/// `[c0, c1, c2]`, draws the challenge, folds every table, updates `claim`.
fn quadratic_round(
    transcript: &mut impl Transcript,
    tables: &mut [(&mut Vec<F>, &mut Vec<F>)],
    claim: &mut F,
    half: &F,
    prime: &FieldConfig,
) -> Result<([F; 3], F), ProtocolError> {
    let pairs = tables[0].0.len() / 2;
    let [e0, e2] = {
        let views: Vec<(&[F], &[F])> = tables.iter().map(|(a, b)| (&a[..], &b[..])).collect();
        accumulate::<F, 2>(pairs, prime, |acc, j| {
            for (a, b) in &views {
                let (a0, a1, b0, b1) = (a[2 * j], a[2 * j + 1], b[2 * j], b[2 * j + 1]);
                prime.mul_acc(&mut acc[0], &a0, &b0);
                let a2 = prime.sub(&prime.add(&a1, &a1), &a0);
                let b2 = prime.sub(&prime.add(&b1, &b1), &b0);
                prime.mul_acc(&mut acc[1], &a2, &b2);
            }
        })
    };
    let e1 = prime.sub(claim, &e0);
    // c2 = (e2 − 2 e1 + e0) / 2, c1 = e1 − e0 − c2.
    let c2 = prime.mul(&prime.add(&prime.sub(&e2, &prime.add(&e1, &e1)), &e0), half);
    let c1 = prime.sub(&prime.sub(&e1, &e0), &c2);
    let coefficients = [e0, c1, c2];
    absorb_field_elements(transcript, &coefficients, prime);
    let r: F = squeeze_field(transcript, prime)?;
    *claim = prime.add(&prime.mul(&prime.add(&prime.mul(&c2, &r), &c1), &r), &e0);
    for (a, b) in tables.iter_mut() {
        for table in [&mut **a, &mut **b] {
            let folded = tabulate(pairs, |j| {
                let (x, y) = (table[2 * j], table[2 * j + 1]);
                prime.add(&x, &prime.mul(&r, &prime.sub(&y, &x)))
            });
            *table = folded;
        }
    }
    Ok((coefficients, r))
}

/// The claim-merge sumcheck of `Σ_{x, code} W(x, code) · z(x, code) = claim`,
/// where `W = s · eq(r, (x, code)) + eq(ρ_x, x) · w(code)` is Spartan's scaled
/// terminal weight plus the γ-combined column weights.
///
/// `W` is a sum of two tensors, so the selector variables go first: they need
/// only the per-block sums `Σ_x eq(r_x, x) z(x, code)` and
/// `Σ_x eq(ρ_x, x) z(x, code)` (two passes over the nonzero blocks, products
/// of field elements with small integers). After the selector point `σ` is
/// bound, the gate variables run on `(α eq(r_x, ·) + β eq(ρ_x, ·)) · z̃(·, σ)`
/// with `α = s · eq(r_sel, σ)` and `β = w̃(σ)`. Rounds: selector coordinates
/// then gate coordinates, low first in each; the returned point is
/// `(gate, selector)`, the assignment's own order.
#[allow(clippy::too_many_arguments)]
fn prove_merge(
    transcript: &mut impl Transcript,
    terminal: &ScaledMleEvaluationClaim<F>,
    column_point: &[F],
    block_weights: &[F],
    assignment: &[u128],
    selector_vars: usize,
    mut claim: F,
    prime: &FieldConfig,
) -> Result<(SumcheckProof<F, 3>, Vec<F>, F), ProtocolError> {
    let gate_vars = column_point.len();
    let gates = 1usize << gate_vars;
    let blocks = 1usize << selector_vars;
    if terminal.point().len() != gate_vars + selector_vars
        || assignment.len() != gates * blocks
        || block_weights.len() != blocks
    {
        return Err(ProtocolError::InvalidLookupSpec);
    }
    let half = {
        let inverse = field::FieldOps::inverse_ct(prime, &F::from_with_cfg(2u64, prime));
        *inverse.value()
    };
    let (r_gate, r_selector) = terminal.point().split_at(gate_vars);
    let eq_r = eq_table(r_gate, prime);
    let eq_rho = eq_table(column_point, prime);
    let block = |code: usize| &assignment[code * gates..(code + 1) * gates];
    let nonzero: Vec<usize> = (0..blocks)
        .filter(|&code| block(code).iter().any(|value| *value != 0))
        .collect();

    // Selector rounds on (s · eq(r_sel, ·), Z_r) + (w, Z_ρ).
    let mut z_r = vec![prime.zero(); blocks];
    let mut z_rho = vec![prime.zero(); blocks];
    for &code in &nonzero {
        [z_r[code], z_rho[code]] = integer_dots(block(code), &eq_r, &eq_rho, prime);
    }
    let mut spartan_weights: Vec<F> = eq_table(r_selector, prime)
        .iter()
        .map(|e| prime.mul(e, terminal.scale()))
        .collect();
    let mut column_weights = block_weights.to_vec();
    let mut rounds = Vec::with_capacity(gate_vars + selector_vars);
    let mut selector_point = Vec::with_capacity(selector_vars);
    for _ in 0..selector_vars {
        let (coefficients, r) = quadratic_round(
            transcript,
            &mut [
                (&mut spartan_weights, &mut z_r),
                (&mut column_weights, &mut z_rho),
            ],
            &mut claim,
            &half,
            prime,
        )?;
        rounds.push(coefficients);
        selector_point.push(r);
    }
    let (alpha, beta) = (spartan_weights[0], column_weights[0]);

    // Gate rounds on (α eq(r_x, ·) + β eq(ρ_x, ·), z̃(·, σ)).
    let selector_eq = eq_table(&selector_point, prime);
    let mut z = tabulate(gates, |x| {
        let mut acc = IntAcc::zero();
        for &code in &nonzero {
            let value = assignment[code * gates + x];
            if value != 0 {
                prime.mul_acc(&mut acc, &selector_eq[code], &value);
            }
        }
        prime.reduce(acc)
    });
    let mut w = tabulate(gates, |x| {
        prime.add(&prime.mul(&alpha, &eq_r[x]), &prime.mul(&beta, &eq_rho[x]))
    });
    drop((eq_r, eq_rho));
    let mut gate_point = Vec::with_capacity(gate_vars);
    for _ in 0..gate_vars {
        let (coefficients, r) =
            quadratic_round(transcript, &mut [(&mut w, &mut z)], &mut claim, &half, prime)?;
        rounds.push(coefficients);
        gate_point.push(r);
    }
    let final_claim = prime.mul(&w[0], &z[0]);
    gate_point.extend(selector_point);
    Ok((
        SumcheckProof {
            round_polynomials: rounds,
        },
        gate_point,
        final_claim,
    ))
}

/// Steps 1–3 for the verifier.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_phase<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    spec: &S,
    lookup: &LookupSpec,
    security: &IopSecurityParams,
    grinding_bits: Option<u32>,
    proof: &LookupProof,
    prime: &FieldConfig,
    terminal: ScaledMleEvaluationClaim<F>,
) -> Result<(ScaledMleEvaluationClaim<F>, VerifiedLookup), ProtocolError> {
    let _scope = tracing::info_span!("step3:lookup_verify").entered();
    let gate_vars = spec.gate_vars();
    let selector_vars = spec.block_table().selector_vars();
    let value_bits = lookup.value_bits(spec)?;
    let layout = MultiplicityLayout::new(
        lookup.table.log_len(),
        (lookup.columns.len() as u128) << gate_vars,
    )?;
    let opener = multiplicity_opener(&layout, security)?;
    validate_commitment(&layout.params, &proof.commitment, opener.pcs().prover_config())?;
    layout.absorb(transcript, &proof.commitment, &opener.digest());
    let ood = bind_verifier_ood(
        transcript,
        opener.packed_vars(),
        opener.standalone_ood(),
        proof.opening.ood(),
    )
    .map_err(ProtocolError::Bitz)?;

    let statement = lookup.statement(gate_vars, value_bits, security.lambda, modulus_bits(prime));
    let (point, value, merged) = match grinding_bits {
        Some(bits) => {
            let mut grinder = VerifierGrindingTranscript::<_>::new_in_domain(
                transcript,
                bits,
                &proof.piop_nonces,
                LOOKUP_PIOP_GRINDING,
            );
            let out = verify_logup_and_merge(
                &mut grinder,
                &statement,
                lookup,
                selector_vars,
                proof,
                prime,
                &terminal,
            )?;
            grinder.finish()?;
            out
        }
        None => {
            if !proof.piop_nonces.is_empty() {
                return Err(ProtocolError::LookupProofShape);
            }
            verify_logup_and_merge(
                transcript,
                &statement,
                lookup,
                selector_vars,
                proof,
                prime,
                &terminal,
            )?
        }
    };
    Ok((
        merged,
        VerifiedLookup {
            layout,
            opener,
            ood,
            point,
            value,
        },
    ))
}

fn verify_logup_and_merge(
    transcript: &mut impl Transcript,
    statement: &LookupStatement<'_, Table>,
    lookup: &LookupSpec,
    selector_vars: usize,
    proof: &LookupProof,
    prime: &FieldConfig,
    terminal: &ScaledMleEvaluationClaim<F>,
) -> Result<(Vec<F>, F, ScaledMleEvaluationClaim<F>), ProtocolError> {
    let claims = verify_logup::<F, Table>(transcript, statement, &proof.logup, prime)?;
    absorb_spartan_message(transcript, MERGE_TAG, &[]);
    let gamma: F = squeeze_field(transcript, prime)?;
    let gate_vars = statement.column_vars;
    let block_weights = lookup.block_weights(&gamma, selector_vars, prime);
    let claim = merged_claim_value(terminal, &claims.column_evaluations, &gamma, prime);
    let rounds = gate_vars + selector_vars;
    let (challenges, final_claim) = proof.merge.verify_with_round_boundary(
        transcript,
        claim,
        rounds,
        prime,
        &mut UngrindedRoundBoundary,
    )?;
    // Selector rounds come first; the claim's point is (gate, selector).
    let point: Vec<F> = challenges[selector_vars..]
        .iter()
        .chain(&challenges[..selector_vars])
        .copied()
        .collect();
    let scale = merged_weight(
        terminal,
        &claims.column_point,
        &block_weights,
        gate_vars,
        &point,
        prime,
    )?;
    Ok((
        claims.multiplicity_point,
        claims.multiplicity_evaluation,
        ScaledMleEvaluationClaim::new(point.into_boxed_slice(), scale, final_claim),
    ))
}

/// Step 4 for the prover: open `μ̃(ρ_t)` against the multiplicity
/// commitment.
pub(crate) fn prove_opening<T: Transcript + Send>(
    transcript: &mut T,
    proved: ProvedLookup,
    prime: &FieldConfig,
) -> Result<LookupProof, ProtocolError> {
    let _scope = tracing::info_span!("step5:lookup_open_prove").entered();
    let params = proved.opener.params(modulus_u128(prime))?;
    let (rows, columns) = proved.layout.weights(&proved.point, prime);
    let target = u128::from(prime.to_integer(&proved.value));
    let claim = LinearClaim::new(&params, rows, columns, target)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup claim: {error:?}")))?;
    let ood = proved.ood.opening_claim(transcript, &proved.hint);
    let tag = fork_tag(transcript);
    let mut state = build_prover(MULTIPLICITY_SESSION, &tag);
    BitZProver::new(params, WINDOW)
        .prove(
            &claim,
            proved.opener.pcs(),
            &proved.hint,
            &mut state,
            ood.as_ref().map(|claim| (claim.point.as_slice(), claim.y)),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup open: {error:?}")))?;
    Ok(LookupProof {
        commitment: proved.commitment,
        logup: proved.logup,
        merge: proved.merge,
        piop_nonces: proved.piop_nonces,
        opening: BitZOpeningProof {
            transcript: state.finish(),
            ood: ood.map(|claim| claim.round),
        },
    })
}

/// Step 4 for the verifier.
pub(crate) fn verify_opening<T: Transcript + Send>(
    transcript: &mut T,
    verified: VerifiedLookup,
    proof: &LookupProof,
    prime: &FieldConfig,
) -> Result<(), ProtocolError> {
    let _scope = tracing::info_span!("step5:lookup_open_verify").entered();
    let params = verified.opener.params(modulus_u128(prime))?;
    let (rows, columns) = verified.layout.weights(&verified.point, prime);
    let target = u128::from(prime.to_integer(&verified.value));
    let claim = LinearClaim::new(&params, rows, columns, target)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup claim: {error:?}")))?;
    let ood = verified
        .ood
        .opening_claim(transcript, verified.opener.packed_vars(), proof.opening.ood())
        .map_err(ProtocolError::Bitz)?;
    let tag = fork_tag(transcript);
    let state = build_verifier(MULTIPLICITY_SESSION, &tag, &proof.opening.transcript);
    BitZVerifier::new(params, WINDOW)
        .verify(
            &claim,
            verified.opener.pcs(),
            Root(proof.commitment.root),
            state,
            ood.as_ref().map(|claim| (claim.point.as_slice(), claim.y)),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup verify: {error:?}")))
}

impl From<LookupError> for ProtocolError {
    fn from(value: LookupError) -> Self {
        Self::Lookup(value)
    }
}

/// Test-only deviations of the prover, for building forged proofs the
/// verifier must reject. Thread-local, reset when the guard drops.
#[cfg(test)]
pub(crate) mod cheat {
    use std::cell::{Cell, RefCell};

    use super::{LookupTable, Table};

    thread_local! {
        static DROP_OFF_TABLE: Cell<bool> = const { Cell::new(false) };
        static ASSIGNMENT: RefCell<Option<Vec<u128>>> = const { RefCell::new(None) };
    }

    /// Resets every deviation on drop.
    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            DROP_OFF_TABLE.with(|flag| flag.set(false));
            ASSIGNMENT.with(|slot| slot.borrow_mut().take());
        }
    }

    /// The prover counts only the values that are in the table and silently
    /// skips the others, instead of refusing the witness.
    pub(crate) fn drop_off_table() -> Guard {
        DROP_OFF_TABLE.with(|flag| flag.set(true));
        Guard
    }

    /// The prover runs LogUp and the claim merge on `assignment` instead of
    /// the committed witness's.
    pub(crate) fn substitute_assignment(assignment: Vec<u128>) -> Guard {
        ASSIGNMENT.with(|slot| *slot.borrow_mut() = Some(assignment));
        Guard
    }

    pub(super) fn drops_off_table() -> bool {
        DROP_OFF_TABLE.with(Cell::get)
    }

    pub(super) fn assignment() -> Option<Vec<u128>> {
        ASSIGNMENT.with(|slot| slot.borrow().clone())
    }

    pub(super) fn in_table_counts(table: &Table, columns: &[Vec<u128>]) -> Vec<u64> {
        let mut counts = vec![0u64; 1usize << table.log_len()];
        for value in columns.iter().flatten() {
            if let Some(index) = table.index_of(*value) {
                counts[index] += 1;
            }
        }
        counts
    }
}
