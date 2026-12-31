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
//!    `μ(t)` as bits, after `q` was drawn, with the same Reed–Solomon code
//!    and position count as the relation's commitment ([`LookupGeometry`]);
//!    the commitment and its Round 0 are bound.
//! 2. **LogUp-GKR** ([`crate::piop::lookup::logup`]) with a ground `β`. It
//!    leaves `f̃_i(ρ_x)` for every column and `μ̃(ρ_t)`.
//! 3. **Claim merge.** One quadratic sumcheck over the assignment reduces
//!    Spartan's terminal claim `s · z̃(r) = v` and the column claims (linear
//!    forms of `z̃(ρ_x, code)`) to one scaled claim `W̃(r'') · z̃(r'') = v''`
//!    that bitification and the relation's opening consume unchanged. Its
//!    weight is a sum of two tensors, so the selector variables are bound
//!    first, from per-block sums ([`prove_merge`]).
//! 4. **Joint opening.** Bitification turns the merged claim into the
//!    relation's BitZ claim; `μ̃(ρ_t)` is a BitZ claim on the multiplicity
//!    tensor. Each one's integer folds and GKR forest run on their own
//!    commitment, and the two binary claims they leave are opened together
//!    ([`crate::joint`]): one sumcheck over the virtual concatenation of the
//!    two committed witnesses, one ring switch, one Ligerito continuation
//!    authenticated against both Merkle roots. The second commitment costs
//!    its own folds and forest and one more Merkle multiproof at Ligerito's
//!    first level.
//!
//! Every challenge of steps 2–3 sits behind the PIOP grinding boundary of
//! the relation's profile, exactly like Spartan's.

use field::{BatchMulAcc, MergeAccumulator, Reduce, RingOps};
use flock_core::{
    merkle::{Hash, HashKind},
    pcs::{commit::Commitment, ligerito::LigeritoProof},
};

use crate::{
    bitz::{
        BitZParams, BitZProver, BitZVerifier, LinearClaim, Shape, WINDOW, build_prover,
        build_verifier, forest::nibble_rows_for,
        reduce::{gkr_exit_prove_with, gkr_exit_verify},
        transcript::Proof as BitzTranscriptProof,
    },
    joint::{self, BinaryClaim},
    ligerito::RingSwitchProof,
    ligerito_flock::{
        FlockCommitHint, OodProverClaim, OodRound, ResolvedLigerito,
        bind_prover_ood, bind_verifier_ood, commit_rs_flock_from_rows,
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
    FieldConfig, ProtocolError, ProvedPrefix, RelationSpec, SpartanBitzField, VerifiedPrefix,
    bitz_opener::{fork_tag, linear_claim, modulus_u128, opening_params},
    packed_variables,
};

type F = SpartanBitzField;

const MULTIPLICITY_TAG: &[u8] = b"bitz/lookup/multiplicity-commitment/v1";
const MERGE_TAG: &[u8] = b"bitz/lookup/claim-merge/v1";
const LOOKUP_PIOP_GRINDING: &[u8] = b"bitz/lookup/grinding/piop/v1";
const MAIN_GKR_SESSION: &[u8] = b"bitz/lookup/main-gkr/v1";
const MULTIPLICITY_GKR_SESSION: &[u8] = b"bitz/lookup/multiplicity-gkr/v1";
const GKR_BINDING_TAG: &[u8] = b"bitz/lookup/gkr-narg/v1";
const JOINT_TAG: &[u8] = b"bitz/lookup/joint-opening/v1";
const JOINT_STATEMENT_LABEL: &[u8] = b"bitz/lookup/joint-statement/v1";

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
/// coordinates (zero multiplicities) so the tensor has the packed size the
/// joint opening asks for ([`LookupGeometry`]). Cell `(b, c)` of bit `j` of entry `t`: `c` = the low `col_vars`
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
    /// `log₂` of the bit slots a multiplicity of at most `max_count` takes.
    fn slot_vars(max_count: u128) -> Result<usize, ProtocolError> {
        let bits = (128 - max_count.max(1).leading_zeros()) as usize;
        let slot_vars = bits.next_power_of_two().trailing_zeros() as usize;
        if slot_vars > 6 {
            return Err(ProtocolError::InvalidLookupSpec);
        }
        Ok(slot_vars)
    }

    /// The smallest packed size (`log₂` of 128-bit words) that holds the
    /// multiplicities of a `2^table_vars`-entry table.
    fn min_packed_log(table_vars: usize, max_count: u128) -> Result<usize, ProtocolError> {
        Ok((table_vars + Self::slot_vars(max_count)?).saturating_sub(7))
    }

    /// For a table of `2^table_vars` entries, multiplicities at most
    /// `max_count`, and `2^packed_log` committed 128-bit words.
    pub fn new(table_vars: usize, max_count: u128, packed_log: usize) -> Result<Self, ProtocolError> {
        let slot_vars = Self::slot_vars(max_count)?;
        let log_bits = packed_log + 7;
        let entry_vars = log_bits
            .checked_sub(slot_vars)
            .filter(|&entry_vars| entry_vars >= table_vars)
            .ok_or(ProtocolError::InvalidLookupSpec)?;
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

}

/// The geometry of a lookup relation's two commitments and their joint
/// opening: the relation's tensor (branch 0) and the multiplicity tensor
/// (branch 1) are committed with the same Reed–Solomon code, rate and
/// position count, so one Ligerito continuation opens both
/// ([`joint::Geometry`]: 16 virtual lanes per position).
#[derive(Clone, Debug)]
pub(crate) struct LookupGeometry {
    pub(crate) joint: joint::Geometry,
    pub(crate) multiplicity: MultiplicityLayout,
    pub(crate) log_inv_rate: usize,
    pub(crate) merkle_hash: HashKind,
}

impl LookupGeometry {
    /// The packed sizes of the two tensors: the relation's, and the
    /// multiplicities' grown to at least an eighth of it (the joint opening
    /// gives the larger one 8 lanes per position). A multiplicity tensor
    /// more than 8 times larger than the relation's is refused.
    fn packed_logs<S: RelationSpec>(spec: &S, lookup: &LookupSpec) -> Result<[usize; 2], ProtocolError> {
        let main = packed_variables(&spec.committed_layout())?;
        let max_count = (lookup.columns.len() as u128) << spec.gate_vars();
        let minimum = MultiplicityLayout::min_packed_log(lookup.table.log_len(), max_count)?;
        if minimum > main + 3 {
            return Err(ProtocolError::InvalidLookupSpec);
        }
        Ok([main, minimum.max(main.saturating_sub(3)).max(9)])
    }

    /// `log₂` of the virtual packed witness the joint Ligerito opens.
    pub(crate) fn virtual_packed_log<S: RelationSpec>(
        spec: &S,
        lookup: &LookupSpec,
    ) -> Result<usize, ProtocolError> {
        let logs = Self::packed_logs(spec, lookup)?;
        Ok(joint::Geometry::new(logs)
            .map_err(|_| ProtocolError::InvalidLookupSpec)?
            .packed_log())
    }

    /// The geometry under the opener's Ligerito configuration, which must be
    /// resolved at [`Self::virtual_packed_log`] with 16 lanes at level 0.
    pub(crate) fn new<S: RelationSpec>(
        spec: &S,
        lookup: &LookupSpec,
        config: &flock_core::pcs::ligerito::ProverConfig,
    ) -> Result<Self, ProtocolError> {
        let logs = Self::packed_logs(spec, lookup)?;
        let joint = joint::Geometry::new(logs).map_err(|_| ProtocolError::InvalidLookupSpec)?;
        let &log_inv_rate = config
            .log_inv_rates
            .first()
            .ok_or(ProtocolError::InvalidBitzParameters)?;
        if config.initial_k != joint.virtual_lane_log
            || config.initial_log_msg_cols != joint.position_log
            || log_inv_rate == 0
            || joint.physical_logs != logs
        {
            return Err(ProtocolError::UnsupportedLookup);
        }
        let multiplicity = MultiplicityLayout::new(
            lookup.table.log_len(),
            (lookup.columns.len() as u128) << spec.gate_vars(),
            logs[1],
        )?;
        Ok(Self {
            joint,
            multiplicity,
            log_inv_rate,
            merkle_hash: config.merkle_hash,
        })
    }

    /// Commits the bit rows of branch `branch` (`layout` its tensor).
    fn commit(&self, branch: usize, layout: &IntegerMatrixLayout, rows: Vec<Vec<u64>>) -> FlockCommitHint {
        commit_rs_flock_from_rows(
            layout,
            rows.into(),
            None,
            self.log_inv_rate,
            self.joint.lane_logs[branch],
            self.merkle_hash,
            false,
        )
    }

    /// Commits the relation's bit rows (validated by the caller).
    pub(crate) fn commit_main(&self, layout: &IntegerMatrixLayout, rows: Vec<Vec<u64>>) -> FlockCommitHint {
        self.commit(0, layout, rows)
    }

    /// Checks a commitment of branch `branch` against the geometry.
    pub(crate) fn validate(&self, branch: usize, commitment: &Commitment) -> Result<(), ProtocolError> {
        let params = &commitment.params;
        if params.m != self.joint.physical_logs[branch] + 7
            || params.log_inv_rate != self.log_inv_rate
            || params.log_batch_size != self.joint.lane_logs[branch]
            || params.profile != Default::default()
            || params.merkle_hash != self.merkle_hash
        {
            return Err(ProtocolError::CommitmentConfigMismatch);
        }
        Ok(())
    }

    /// Binds the multiplicity layout, the joint geometry and the
    /// multiplicity commitment.
    fn absorb(&self, transcript: &mut impl Transcript, commitment: &Commitment) {
        let layout = &self.multiplicity;
        let mut payload = Vec::new();
        for value in [
            layout.slot_vars,
            layout.table_vars,
            layout.entry_vars,
            layout.params.row_vars,
            layout.params.col_vars,
            self.joint.logs[0],
            self.joint.logs[1],
            self.joint.position_log,
            self.joint.virtual_lane_log,
            self.log_inv_rate,
        ] {
            payload.extend_from_slice(&(value as u64).to_le_bytes());
        }
        payload.extend_from_slice(&commitment.root);
        absorb_spartan_message(transcript, MULTIPLICITY_TAG, &payload);
    }

    /// The joint Ligerito's statement identifier: both roots and the shape.
    fn statement(&self, roots: &[Hash; 2]) -> Hash {
        let mut hasher = blake3::Hasher::new();
        hasher.update(JOINT_STATEMENT_LABEL);
        for value in [self.joint.logs[0], self.joint.logs[1], self.log_inv_rate] {
            hasher.update(&(value as u64).to_le_bytes());
        }
        for root in roots {
            hasher.update(root);
        }
        *hasher.finalize().as_bytes()
    }

    /// The committed lanes of each branch in a virtual level-0 row:
    /// `(offset, width)`.
    fn real_lanes(&self) -> [(usize, usize); 2] {
        [0, 1].map(|branch| (self.joint.offset(branch), 1 << self.joint.lane_logs[branch]))
    }

    /// Drops the public zero lanes from the level-0 rows.
    fn strip_zero_lanes(&self, proof: &mut LigeritoProof) {
        let lanes = self.real_lanes();
        for row in &mut proof.initial_proof.opened_rows {
            *row = lanes
                .iter()
                .flat_map(|&(offset, width)| row[offset..offset + width].iter().copied())
                .collect();
        }
    }

    /// Restores the public zero lanes of [`Self::strip_zero_lanes`]'s rows.
    fn fill_zero_lanes(&self, proof: &LigeritoProof) -> Result<LigeritoProof, ProtocolError> {
        let lanes = self.real_lanes();
        let width: usize = lanes.iter().map(|&(_, width)| width).sum();
        let mut filled = proof.clone();
        for row in &mut filled.initial_proof.opened_rows {
            if row.len() != width {
                return Err(ProtocolError::LookupProofShape);
            }
            let mut full = vec![flock_core::field::Gf128::ZERO; self.joint.lanes()];
            let mut words = row.iter().copied();
            for &(offset, width) in &lanes {
                for slot in &mut full[offset..offset + width] {
                    *slot = words.next().expect("width checked");
                }
            }
            *row = full;
        }
        Ok(filled)
    }
}

/// The joint opening of the two commitments.
#[derive(Clone, Debug)]
pub struct JointOpeningProof {
    /// The sumcheck over the virtual witness: `[c0, c2]` per round and the
    /// terminal witness evaluation.
    pub sumcheck_rounds: Vec<[crate::poly::univariate::binary_gf128::Gf128; 2]>,
    pub sumcheck_value: crate::poly::univariate::binary_gf128::Gf128,
    pub ring: RingSwitchProof,
    pub ligerito: LigeritoProof,
    /// Level-0 Merkle multiproofs, one per root.
    pub paths: [Vec<Hash>; 2],
}

/// The lookup part of a proof.
#[derive(Clone, Debug)]
pub struct LookupProof {
    pub commitment: Commitment,
    /// Round 0 of the multiplicity commitment (Johnson openers).
    pub multiplicity_ood: Option<OodRound>,
    pub logup: LogupProof<F>,
    pub merge: SumcheckProof<F, 3>,
    pub piop_nonces: Vec<u64>,
    /// The multiplicity claim's integer folds and GKR forest.
    pub multiplicity_gkr: BitzTranscriptProof,
    pub joint: JointOpeningProof,
}

impl LookupProof {
    /// Serialized size: field elements as 16 bytes, nonces as 8, hashes as
    /// 32, the folds-and-forest stream as is. The Ligerito proof's level-0
    /// rows carry only the committed lanes (the verifier refills the virtual
    /// witness's public zero lanes).
    pub fn size_bytes(&self) -> usize {
        let joint = &self.joint;
        (self.logup.payload_elements() + 3 * self.merge.round_polynomials.len()) * 16
            + 8 * (1 + self.piop_nonces.len())
            + 32
            + self.multiplicity_ood.as_ref().map_or(0, |round| 16 + 8 * usize::from(round.nonce.is_some()))
            + self.multiplicity_gkr.narg_string.len()
            + self.multiplicity_gkr.hints.len()
            + 16 * (2 * joint.sumcheck_rounds.len() + 1)
            + 16 * joint.ring.s_v.len()
            + joint.ligerito.size_bytes()
            + 32 * (joint.paths[0].len() + joint.paths[1].len())
    }
}

/// The prover's lookup state between the PIOP and the openings.
pub(crate) struct ProvedLookup {
    commitment: Commitment,
    logup: LogupProof<F>,
    merge: SumcheckProof<F, 3>,
    piop_nonces: Vec<u64>,
    hint: FlockCommitHint,
    ood: Option<OodProverClaim>,
    point: Vec<F>,
    value: F,
}

/// The verifier's lookup state between the PIOP and the openings.
pub(crate) struct VerifiedLookup {
    ood: Option<crate::ligerito_flock::OodVerifierClaim>,
    point: Vec<F>,
    value: F,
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
    geometry: &LookupGeometry,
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

    // Step 1: the multiplicity commitment and its Round 0 (the relation's
    // Round-0 parameters: the same level-0 code, at the joint size).
    let layout = &geometry.multiplicity;
    let hint = {
        let _scope = tracing::info_span!("step3:lookup_commit").entered();
        geometry.commit(1, &layout.params, layout.bit_rows(&counts))
    };
    geometry.absorb(transcript, &hint.commitment);
    let ood = bind_prover_ood(transcript, &hint, security.ood)
        .opening_claim(transcript, &hint);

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
    geometry: &LookupGeometry,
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
    geometry.validate(1, &proof.commitment)?;
    geometry.absorb(transcript, &proof.commitment);
    let ood = bind_verifier_ood(
        transcript,
        geometry.joint.physical_logs[1],
        security.ood,
        proof.multiplicity_ood.as_ref(),
    )
    .map_err(ProtocolError::Bitz)?
    .opening_claim(
        transcript,
        geometry.joint.physical_logs[1],
        proof.multiplicity_ood.as_ref(),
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
    Ok((merged, VerifiedLookup { ood, point, value }))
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

/// The native challenge schedule of one claim's folds and forest.
fn prefix_schedule(
    shape: &Shape,
    security: &IopSecurityParams,
) -> Result<crate::bitz::grinding::Schedule, ProtocolError> {
    let geometry = crate::bitz::grinding::Geometry::prefix(shape.log_rows(), shape.log_columns());
    crate::bitz::grinding::Schedule::new(security.native_policy()?, geometry)
        .map_err(|_| ProtocolError::UnsupportedProfile)
}

/// Binds a fork's folds-and-forest stream on the outer transcript.
fn bind_gkr(transcript: &mut impl Transcript, session: &[u8], narg: &[u8]) {
    let mut payload = blake3::hash(session).as_bytes().to_vec();
    payload.extend_from_slice(blake3::hash(narg).as_bytes());
    absorb_spartan_message(transcript, GKR_BINDING_TAG, &payload);
}

/// The BitZ claim `μ̃(point) = value` on the multiplicity tensor.
fn multiplicity_claim(
    geometry: &LookupGeometry,
    params: &BitZParams,
    point: &[F],
    value: &F,
    prime: &FieldConfig,
) -> Result<LinearClaim, ProtocolError> {
    let (rows, columns) = geometry.multiplicity.weights(point, prime);
    let target = u128::from(prime.to_integer(value));
    LinearClaim::new(params, rows, columns, target)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup claim: {error:?}")))
}

/// One claim's integer folds and GKR forest on a fork, down to the binary
/// claim the joint opening takes.
fn prove_gkr<T: Transcript + Send>(
    transcript: &mut T,
    session: &[u8],
    bridge_digest: &[u8; 32],
    params: BitZParams,
    claim: &LinearClaim,
    hint: &FlockCommitHint,
    security: &IopSecurityParams,
) -> Result<(BitzTranscriptProof, BinaryClaim), ProtocolError> {
    let tag = fork_tag(transcript);
    let mut state = build_prover(session, &tag);
    let shape = *params.shape();
    state.public_message(bridge_digest);
    state.public_message(hint.root());
    state.public_message(&params);
    state.public_message(claim);
    state
        .start_native(prefix_schedule(&shape, security)?)
        .map_err(|_| ProtocolError::UnsupportedProfile)?;
    let nibble = nibble_rows_for(shape.log_rows(), shape.log_columns(), hint.packed_cols());
    let fold = BitZProver::new(params, WINDOW)
        .send_fold_with(claim, hint.rows(), nibble.as_ref(), &mut state)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("lookup fold: {error:?}")))?;
    let (low, high_point, value) =
        gkr_exit_prove_with(&mut state, &fold, &shape, hint.packed_cols(), nibble);
    let proof = state.finish();
    bind_gkr(transcript, session, &proof.narg_string);
    Ok((
        proof,
        BinaryClaim {
            low,
            high_point,
            value,
        },
    ))
}

/// [`prove_gkr`]'s verifier.
#[allow(clippy::too_many_arguments)]
fn verify_gkr<T: Transcript + Send>(
    transcript: &mut T,
    session: &[u8],
    bridge_digest: &[u8; 32],
    params: BitZParams,
    claim: &LinearClaim,
    root: &Hash,
    proof: &BitzTranscriptProof,
    security: &IopSecurityParams,
) -> Result<BinaryClaim, ProtocolError> {
    let reject = |what: &str| ProtocolError::LigeritoConfig(format!("lookup verify: {what}"));
    let tag = fork_tag(transcript);
    let mut state = build_verifier(session, &tag, proof);
    let shape = *params.shape();
    state.public_message(bridge_digest);
    state.public_message(root);
    state.public_message(&params);
    state.public_message(claim);
    state
        .start_native(prefix_schedule(&shape, security)?)
        .map_err(|_| ProtocolError::UnsupportedProfile)?;
    let fold = BitZVerifier::new(params, WINDOW)
        .receive_fold(claim, &mut state)
        .map_err(|error| reject(&format!("fold {error:?}")))?;
    let (low, high_point, value) =
        gkr_exit_verify(&mut state, &fold, &shape).map_err(|error| reject(&format!("{error:?}")))?;
    state.check_eof().map_err(|_| reject("trailing data"))?;
    bind_gkr(transcript, session, &proof.narg_string);
    Ok(BinaryClaim {
        low,
        high_point,
        value,
    })
}

fn joint_error(error: joint::Error) -> ProtocolError {
    ProtocolError::LigeritoConfig(format!("lookup joint opening: {error}"))
}

/// The Round-0 claims of both commitments as claims on the virtual witness.
fn embedded_oods(
    geometry: &LookupGeometry,
    claims: [Option<(&[crate::poly::univariate::binary_gf128::Gf128], crate::poly::univariate::binary_gf128::Gf128)>; 2],
) -> Vec<(Vec<crate::poly::univariate::binary_gf128::Gf128>, crate::poly::univariate::binary_gf128::Gf128)> {
    claims
        .into_iter()
        .enumerate()
        .filter_map(|(branch, claim)| {
            claim.map(|(point, y)| (geometry.joint.embed_packed_point(branch, point), y))
        })
        .collect()
}

/// Step 4 for the prover: the relation's and the multiplicities' folds and
/// forests, then their joint opening. Returns the relation's
/// folds-and-forest stream and the lookup part of the proof.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prove_opening<T: Transcript + Send>(
    transcript: &mut T,
    geometry: &LookupGeometry,
    resolved: &ResolvedLigerito,
    security: &IopSecurityParams,
    main_layout: &IntegerMatrixLayout,
    main_hint: &FlockCommitHint,
    main_ood: Option<&OodProverClaim>,
    proved: &ProvedPrefix,
    lookup: ProvedLookup,
) -> Result<(BitzTranscriptProof, LookupProof), ProtocolError> {
    let _scope = tracing::info_span!("step5:lookup_open_prove").entered();
    let prime = &proved.prime;
    let q = modulus_u128(prime);

    let main_params = opening_params(main_layout, q)?;
    let main_claim = linear_claim(&main_params, &proved.opening, &proved.table, prime)?;
    let (main_gkr, main_binary) = {
        let _scope = tracing::info_span!("step5:lookup_main_gkr").entered();
        prove_gkr(
            transcript,
            MAIN_GKR_SESSION,
            &proved.bridge_digest,
            main_params,
            &main_claim,
            main_hint,
            security,
        )?
    };
    let multiplicity_params = opening_params(&geometry.multiplicity.params, q)?;
    let claim = multiplicity_claim(geometry, &multiplicity_params, &lookup.point, &lookup.value, prime)?;
    let (multiplicity_gkr, multiplicity_binary) = {
        let _scope = tracing::info_span!("step5:lookup_multiplicity_gkr").entered();
        prove_gkr(
            transcript,
            MULTIPLICITY_GKR_SESSION,
            &proved.bridge_digest,
            multiplicity_params,
            &claim,
            &lookup.hint,
            security,
        )?
    };

    // The joint sumcheck over the virtual concatenation of both witnesses.
    absorb_spartan_message(transcript, JOINT_TAG, &[]);
    let sources = [main_hint.packed_message(), lookup.hint.packed_message()];
    let (sumcheck, point) = {
        let _scope = tracing::info_span!("step5:lookup_joint_sumcheck").entered();
        let mut scratch = joint::sumcheck::Scratch::default();
        let (claim, input) = joint::sumcheck::inputs(
            transcript,
            &geometry.joint,
            sources,
            [&main_binary, &multiplicity_binary],
            &mut scratch,
        );
        let output = crate::sumcheck::inner::prove_inner_sumcheck(
            &field::Gf128Ops,
            transcript,
            claim,
            input,
            (),
            &mut UngrindedRoundBoundary,
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("joint sumcheck: {error:?}")))?;
        joint::sumcheck::encode(transcript, output)
    };

    // One ring switch and one Ligerito continuation against both roots.
    let _scope = tracing::info_span!("step5:lookup_joint_opening").entered();
    let packed = geometry.joint.virtual_packed(sources);
    let oods = embedded_oods(
        geometry,
        [
            main_ood.map(|claim| claim.value.expect_base()),
            lookup.ood.as_ref().map(|claim| claim.value.expect_base()),
        ],
    );
    let oods: Vec<_> = oods.iter().map(|(z, y)| (&z[..], *y)).collect();
    let roots = [*main_hint.root(), *lookup.hint.root()];
    let mut opening = joint::opening::prove(
        transcript,
        &geometry.joint,
        &geometry.statement(&roots),
        packed,
        &oods,
        resolved,
        [main_hint.flock_prover_data(), lookup.hint.flock_prover_data()],
        &point,
    )
    .map_err(joint_error)?;
    geometry.strip_zero_lanes(&mut opening.ligerito);

    Ok((
        main_gkr,
        LookupProof {
            commitment: lookup.commitment,
            multiplicity_ood: lookup.ood.map(|claim| claim.round),
            logup: lookup.logup,
            merge: lookup.merge,
            piop_nonces: lookup.piop_nonces,
            multiplicity_gkr,
            joint: JointOpeningProof {
                sumcheck_rounds: sumcheck.rounds,
                sumcheck_value: sumcheck.value,
                ring: opening.ring,
                ligerito: opening.ligerito,
                paths: opening.paths,
            },
        },
    ))
}

/// Step 4 for the verifier.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_opening<T: Transcript + Send>(
    transcript: &mut T,
    geometry: &LookupGeometry,
    resolved: &ResolvedLigerito,
    security: &IopSecurityParams,
    main_layout: &IntegerMatrixLayout,
    main_root: &Hash,
    main_gkr: &BitzTranscriptProof,
    main_ood: Option<&crate::ligerito_flock::OodVerifierClaim>,
    verified: &VerifiedPrefix,
    lookup: VerifiedLookup,
    proof: &LookupProof,
) -> Result<(), ProtocolError> {
    let _scope = tracing::info_span!("step5:lookup_open_verify").entered();
    let prime = &verified.prime;
    let q = modulus_u128(prime);

    let main_params = opening_params(main_layout, q)?;
    let main_claim = linear_claim(&main_params, &verified.opening, &verified.table, prime)?;
    let main_binary = verify_gkr(
        transcript,
        MAIN_GKR_SESSION,
        &verified.bridge_digest,
        main_params,
        &main_claim,
        main_root,
        main_gkr,
        security,
    )?;
    let multiplicity_params = opening_params(&geometry.multiplicity.params, q)?;
    let claim = multiplicity_claim(geometry, &multiplicity_params, &lookup.point, &lookup.value, prime)?;
    let multiplicity_binary = verify_gkr(
        transcript,
        MULTIPLICITY_GKR_SESSION,
        &verified.bridge_digest,
        multiplicity_params,
        &claim,
        &proof.commitment.root,
        &proof.multiplicity_gkr,
        security,
    )?;

    absorb_spartan_message(transcript, JOINT_TAG, &[]);
    let point = joint::sumcheck::verify(
        transcript,
        &geometry.joint,
        [&main_binary, &multiplicity_binary],
        &joint::sumcheck::Proof {
            rounds: proof.joint.sumcheck_rounds.clone(),
            value: proof.joint.sumcheck_value,
        },
    )
    .map_err(joint_error)?;

    let ligerito = geometry.fill_zero_lanes(&proof.joint.ligerito)?;
    let oods = embedded_oods(
        geometry,
        [
            main_ood.map(|claim| claim.value.expect_base()),
            lookup.ood.as_ref().map(|claim| claim.value.expect_base()),
        ],
    );
    let oods: Vec<_> = oods.iter().map(|(z, y)| (&z[..], *y)).collect();
    let roots = [*main_root, proof.commitment.root];
    joint::opening::verify(
        transcript,
        &geometry.joint,
        &geometry.statement(&roots),
        &roots,
        &point,
        proof.joint.sumcheck_value,
        &oods,
        resolved,
        &proof.joint.ring,
        &ligerito,
        &proof.joint.paths,
    )
    .map_err(joint_error)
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
