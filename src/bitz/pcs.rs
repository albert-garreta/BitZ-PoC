//! Their `pcs` crate over this crate's flock engine: the checked commit, the
//! statement frames, the inner-product sumcheck, the ring switch and the
//! Ligerito opening, with flock's challenger events framed their way.

mod atomic;
use atomic::AtomicChallenger;
use crate::ligerito_flock::grinding_plan::GrindingPlan;
use crate::utils::parallel::{wide_from, wide_if};
use std::sync::Arc;
use core::mem::size_of;

use bincode::Options;
use flock_core::challenger::Challenger;
use flock_core::merkle::{Hash, HashKind};
use flock_core::pcs::commit::PcsParams;
use flock_core::pcs::ligerito::{
    BranchLevel0, FinalProof, LigeritoProfile, LigeritoProof, LigeritoSecurityConfig,
    MergeBranchProver, MergeBranchVerifier, ProverConfig, RecursiveProof, SumcheckMessage,
    VerifierConfig, embedded_security_config, recursive_prover_with_basis,
    recursive_prover_with_basis_merged, recursive_prover_with_basis_precomputed_round0,
    recursive_verifier_with_basis_merged, recursive_verifier_with_basis_succinct,
};
use flock_core::pcs::pack::{LOG_PACKING, PACKING_WIDTH as CLAIM_COUNT};
use flock_core::pcs::ring_switch::{
    build_eq_split, claim_check, eval_rs_eq_finish_from_prefix_binary_q, eval_rs_eq_prefix,
    fold_1b_rows_naive, fold_1b_rows_split, fold_b128_elems, fold_b128_elems_split,
    fold_b128_elems_split_fused, inner_product, split_n_lo, tensor_algebra_transpose,
};
use flock_core::zerocheck::PaddingSpec;
use flock_core::zerocheck::univariate_skip::build_eq;
use spongefish::Encoding;

use super::params::{LinearClaimGf, SumClaimGf, Root, Shape};
use super::sumcheck;
use super::workspace::Workspace;
use super::grinding::{Geometry, Policy, Schedule, Stage};
use super::transcript::{ProverState, PublicTranscript, VerifierState};
use crate::ligerito::xi_combined_rows_packed;
use crate::ligerito_flock::{
    DeepRoundClaim, FlockCommitHint, OodClaim, add_ood_basis, add_ood_basis_ext,
    commit_rs_ligerito_rows, ood_basis_factors, ood_residual_evals, ood_residual_evals_ext,
};
use crate::pcs::IntegerMatrixLayout;
use field::{Gf128 as Gf, Gf128Product};
use flock_core::field::Gf256;
use flock_core::pcs::ligerito::beep::{
    self as beep, BEEP_LABEL, recursive_prover_with_basis_beep,
    recursive_verifier_with_basis_succinct_beep,
};
use flock_core::pcs::ligerito::ext::{
    LigeritoProofExt, recursive_prover_with_basis_ext, recursive_verifier_with_basis_succinct_ext,
};
use flock_core::pcs::tensor_algebra::TensorAlgebra;

const MLE_STATEMENT_LABEL: &[u8] = b"bitz/pcs/mle-opening/v1";
const INNER_PRODUCT_STATEMENT_LABEL: &[u8] = b"bitz/pcs/bit-inner-product/v2";
const INNER_PRODUCT_SUM_STATEMENT_LABEL: &[u8] = b"bitz/pcs/bit-inner-product-sum/v1";
const SUMCHECK_LABEL: &[u8] = b"bitz/pcs/inner-product-sumcheck/v1";
const MLE_CLAIMS_LABEL: &[u8] = b"bitz/pcs/mle-claims/v1";
const CHALLENGES_LABEL: &[u8] = b"bitz/pcs/ring-switch-challenges/v1";
/// The composed caller's Round-0 claim, batched into the Ligerito basis
/// (this crate's addition; absent in their protocol).
const OOD_CLAIM_LABEL: &[u8] = b"bitz/bitz/round0-claim/v1";
/// [`OOD_CLAIM_LABEL`] for a Round-0 claim over GF(2^256).
const OOD_CLAIM_EXT_LABEL: &[u8] = b"bitz/bitz/round0-claim/gf2-256/v1";
const DEEP_CLAIM_LABEL: &[u8] = b"bitz/bitz/round0-claim/beep-deep/v1";
const PROOF_HINT_LIMIT: usize = 64 * 1024 * 1024;

const VECTOR_SQUEEZE_TAG: &[u8] = b"pcs/flock/sample-vector/v1";
const POW_TAG: &[u8] = b"pcs/flock/pow/v1";
const LIGERITO_BASIS_LABEL: &[u8] = b"flock-ligerito-basis-v0";
/// [`LIGERITO_BASIS_LABEL`] of the GF(2^256) opening
/// ([`flock_core::pcs::ligerito::ext`]).
const LIGERITO_BASIS_EXT_LABEL: &[u8] = b"flock-ligerito-basis-ext-v0";
const MAX_OBSERVED_BYTES: usize = 32;

/// Errors from PCS configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Invalid(&'static str),
}

/// Errors from commitment creation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitError {
    RowsShapeMismatch,
}

/// Errors from opening proof creation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProveError {
    PackedWitnessLengthMismatch,
    WeightLengthMismatch,
    PointLengthMismatch,
    ProverDataMismatch,
    InvalidClaim,
    SerializationFailed,
    ProofTooLarge,
    Internal,
}

/// Errors from opening proof verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    WeightLengthMismatch,
    PointLengthMismatch,
    MalformedProof,
    VerificationFailed,
    Internal,
}

/// Controls statement binding for one opening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatementBinding {
    /// Binds the PCS parameters, commitment, query and target.
    Bind,
    /// The caller already bound this query, or bound the statement and proof
    /// messages from which the query is uniquely derived, before PCS challenges.
    AlreadyBound,
}

/// One opening query: an MLE claim or a factored inner-product claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpeningQuery {
    Mle { point: Vec<Gf>, target: Gf },
    InnerProduct { claim: LinearClaimGf },
    /// A short sum of factored claims (a structured virtual opening's
    /// transposed weights), reduced by [`sumcheck::prove_sum`].
    InnerProductSum { claim: SumClaimGf },
}

impl OpeningQuery {
    fn binary_dimensions(&self) -> Option<(usize, usize)> {
        let (rows, columns) = match self {
            Self::Mle { .. } => return None,
            Self::InnerProduct { claim } => (claim.row_weights().len(), claim.column_weights().len()),
            Self::InnerProductSum { claim } => (claim.rows(), claim.columns()),
        };
        Some((rows.max(1).ilog2() as usize, columns.max(1).ilog2() as usize))
    }
}

/// Their `Pcs`: flock parameters for one bit length, with the checked
/// Ligerito configs. The profile is `Fast` on their k = 4 ladder — the
/// crate's embedded `fast` TOML, the same file their `bitz-k4` branch
/// carries.
///
/// At 2^32 bits, repeated openings through this PCS and its clones can
/// retain up to 4 GiB of empty forest capacity and 512 MiB of empty column
/// capacity. Dropping the last clone releases these spares. Clearing the
/// buffers resets their lengths and does not securely erase their contents.
#[derive(Clone, Debug)]
pub struct Pcs {
    pub(crate) workspace: Option<Arc<Workspace>>,
    params: PcsParams,
    prover_config: ProverConfig,
    verifier_config: VerifierConfig,
    final_log_n: usize,
    bit_len: usize,
    packed_len: usize,
    native_policy: Policy,
    flock_plan: Option<Arc<GrindingPlan>>,
    /// The Ligerito challenges live in GF(2^256) (`field = "f256"`): the
    /// opening runs [`recursive_prover_with_basis_ext`] and takes a Round-0
    /// claim over the extension.
    extension: bool,
    /// The ladder is a BEEP ladder ([`flock_core::pcs::ligerito::beep`]):
    /// the opening runs [`recursive_prover_with_basis_beep`], with DEEP
    /// samples at every level. Level 0's are made in Round 0, right after
    /// the commitment, and reach the opening as its Round-0 claim
    /// ([`OodClaim::Deep`]).
    beep: bool,
}

impl Pcs {
    pub(crate) fn with_security_and_work(
        shape: &Shape,
        security: &LigeritoSecurityConfig,
        profile: LigeritoProfile,
        plan: Arc<GrindingPlan>,
    ) -> Result<Self, ConfigError> {
        if !plan.matches(security) {
            return Err(ConfigError::Invalid("work plan is for another security configuration"));
        }
        let mut pcs = Self::with_security(shape, security, profile)?;
        pcs.flock_plan = Some(plan);
        Ok(pcs)
    }

    pub(crate) fn native_policy(&self) -> Policy { self.native_policy }

    pub(crate) fn with_native_policy(mut self, policy: Policy) -> Self {
        self.native_policy = policy;
        self
    }

    pub(crate) fn native_schedule(
        &self, integer: Option<Shape>, binary: Option<(usize, usize)>, ood: Option<OodClaim<'_>>,
    ) -> Result<Schedule, ConfigError> {
        if ood.is_some_and(|claim| claim.vars() != self.params.m - LOG_PACKING) {
            return Err(ConfigError::Invalid("OOD point arity"));
        }
        Schedule::new(
            self.native_policy,
            Geometry {
                integer: integer.map(|shape| (shape.log_rows(), shape.log_columns())),
                binary,
                ring: true,
                // A BEEP ladder's Round-0 claim is not batched: no `η_ood`.
                ood: ood.is_some_and(|claim| claim.batched()),
            },
        )
        .map_err(|_| ConfigError::Invalid("native opening schedule"))
    }

    /// Their scheme as shipped: flock's embedded `fast` ladder for the size.
    pub fn new(shape: &Shape, merkle_hash: HashKind) -> Result<Self, ConfigError> {
        let m = shape.log_bits();
        if m < super::params::MIN_LOG_BITS {
            return Err(ConfigError::Invalid("below the embedded ladders' smallest size"));
        }
        let profile = LigeritoProfile::Fast;
        let security = security_config(m, profile, merkle_hash)?;
        Self::with_security(shape, &security, profile)
    }

    /// The same scheme over any validated flock ladder (the crate's own
    /// resolved selections: unique decoding with fold grinding, a Johnson
    /// ladder at another rate): the commitment is made under the ladder's
    /// level 0 (its rate and interleaving), the opening runs it. `profile`
    /// is the tag the parameter frame carries (the ladder's family).
    pub fn with_security(
        shape: &Shape,
        security: &LigeritoSecurityConfig,
        profile: LigeritoProfile,
    ) -> Result<Self, ConfigError> {
        let m = shape.log_bits();
        if security.m != m {
            return Err(ConfigError::Invalid("security config is for another size"));
        }
        let merkle_hash = security
            .merkle_hash()
            .map_err(|_| ConfigError::Invalid("merkle hash"))?;
        let log_inv_rate = security
            .levels
            .first()
            .map(|level| level.log_inv_rate)
            .ok_or(ConfigError::Invalid("no levels"))?;
        let params = PcsParams {
            m,
            log_inv_rate,
            log_batch_size: security.initial_k,
            profile,
            merkle_hash,
        };
        let (prover_config, verifier_config) = security
            .to_prover_verifier_configs()
            .map_err(|_| ConfigError::Invalid("prover config"))?;
        let mut pcs = Self::from_parts(params, prover_config, verifier_config)?;
        if pcs.beep != beep::is_beep(security) {
            return Err(ConfigError::Invalid(
                "BEEP ladder without DEEP points at level 0",
            ));
        }
        pcs.extension = security.field == "f256";
        Ok(pcs)
    }

    /// The scheme over explicit flock prover/verifier configurations (a
    /// relation that carries its opener as configurations rather than a
    /// security config, like MultiSwap's UDR ladder): the parameter frame
    /// takes the level-0 rate, the initial batch and the hash from the
    /// prover configuration, and both configurations are validated against
    /// the shape as `with_security` validates the derived ones.
    pub fn from_configs(
        shape: &Shape,
        prover_config: ProverConfig,
        verifier_config: VerifierConfig,
    ) -> Result<Self, ConfigError> {
        let m = shape.log_bits();
        let log_inv_rate = *prover_config
            .log_inv_rates
            .first()
            .ok_or(ConfigError::Invalid("no levels"))?;
        let params = PcsParams {
            m,
            log_inv_rate,
            log_batch_size: prover_config.initial_k,
            profile: LigeritoProfile::Fast,
            merkle_hash: prover_config.merkle_hash,
        };
        Self::from_parts(params, prover_config, verifier_config)
    }

    /// The scheme over validated configurations. A configuration with DEEP
    /// points at level 0 is a BEEP ladder's (no Flock configuration has an
    /// out-of-domain sample there: Flock's Johnson opener binds level 0 by
    /// the opened claim itself, unique decoding needs no binding, and
    /// Flock's verifiers reject such a configuration), so the opener is
    /// read off the configuration, as the relations that carry their
    /// opener as configurations need.
    fn from_parts(
        params: PcsParams,
        prover_config: ProverConfig,
        verifier_config: VerifierConfig,
    ) -> Result<Self, ConfigError> {
        let beep = verifier_config
            .ood_samples
            .first()
            .is_some_and(|&points| points > 0);
        let bit_len = 1usize
            .checked_shl(params.m as u32)
            .ok_or(ConfigError::Invalid("bit length overflow"))?;
        let log_n = params.m
            .checked_sub(LOG_PACKING)
            .ok_or(ConfigError::Invalid("m below packing width"))?;
        validate_pcs_verifier_prover(&params, &prover_config, &verifier_config)?;
        let final_log_n =
            validate_verifier_config(&verifier_config, log_n, params.log_batch_size, beep)?;
        let packed_len = 1usize
            .checked_shl(log_n as u32)
            .ok_or(ConfigError::Invalid("packed length overflow"))?;
        Ok(Self {
            workspace: Workspace::for_log_bits(params.m),
            params,
            prover_config,
            verifier_config,
            final_log_n,
            bit_len,
            packed_len,
            native_policy: Policy::UNGRINDED,
            flock_plan: None,
            extension: false,
            beep,
        })
    }

    /// Commits the per-column bit rows (their packed witness in this
    /// crate's row layout) with flock, under this scheme's parameters.
    pub fn commit(
        &self,
        shape: &Shape,
        rows: Vec<Vec<u64>>,
    ) -> Result<(Root, FlockCommitHint), CommitError> {
        if shape.log_bits() != self.params.m
            || rows.len() != shape.columns()
            || rows.iter().any(|row| row.len() * 64 != shape.rows())
        {
            return Err(CommitError::RowsShapeMismatch);
        }
        let hint = commit_rs_ligerito_rows(&shape.layout(), rows, &self.prover_config);
        let root = Root(*hint.root());
        Ok((root, hint))
    }

    pub(super) fn workspace_for(&self, shape: &Shape) -> Option<&Arc<Workspace>> {
        // With fewer than 64 columns, lane padding could exceed 512 MiB.
        self.workspace
            .as_ref()
            .filter(|_| shape.log_bits() == self.params.m && shape.log_columns() >= 6)
    }

    pub fn bit_len(&self) -> usize {
        self.bit_len
    }

    pub fn packed_len(&self) -> usize {
        self.packed_len
    }

    pub fn params(&self) -> &PcsParams {
        &self.params
    }

    pub fn prover_config(&self) -> &ProverConfig {
        &self.prover_config
    }

    pub fn verifier_config(&self) -> &VerifierConfig {
        &self.verifier_config
    }

    /// Their `CommitScheme::prove_lin`.
    ///
    /// `ood`: an out-of-domain claim `MLE[P](point) = y` on the packed
    /// message, bound by the caller before any of its challenges (the
    /// crate's Round 0), to batch into the opening; `None` = as shipped.
    pub fn prove_lin(
        &self,
        hint: &FlockCommitHint,
        query: &OpeningQuery,
        statement_binding: StatementBinding,
        transcript: &mut ProverState,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        self.prove_lin_rows(
            hint,
            hint.rows(),
            hint.packed_cols(),
            query,
            statement_binding,
            transcript,
            ood,
        )
    }

    /// [`Pcs::prove_lin`] with the committed bits presented in the claim's
    /// shape: `rows` (per-column bit rows, 64 bits per word) and, when the
    /// claim has more than a few columns, their 64-lane packing (empty
    /// otherwise). The direct scheme passes the hint's own rows; a virtual
    /// opening passes the committed bits as the one row of a single-column
    /// claim. The bits are the hint's either way, only regrouped.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prove_lin_rows(
        &self,
        hint: &FlockCommitHint,
        rows: &[Vec<u64>],
        packed_cols: &[Vec<u64>],
        query: &OpeningQuery,
        statement_binding: StatementBinding,
        transcript: &mut ProverState,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        if hint.packed_message().len() != self.packed_len {
            return Err(ProveError::PackedWitnessLengthMismatch);
        }
        validate_prover_data(self, hint)?;
        let root = *hint.root();
        let native = self.native_schedule(None, query.binary_dimensions(), ood)
            .map_err(|_| ProveError::InvalidClaim)?;
        transcript.continue_native(native).map_err(|_| ProveError::InvalidClaim)?;
        match query {
            OpeningQuery::Mle { point, target } => {
                let ring_switch = RingSwitch::new(point, self.params.m)?;
                if statement_binding == StatementBinding::Bind {
                    bind_mle_statement(self, &root, point, *target, transcript);
                }
                self.prove_mle(hint, &ring_switch, *target, transcript, ood)
            }
            OpeningQuery::InnerProduct { claim } => {
                validate_inner_product_claim(self, claim)?;
                if statement_binding == StatementBinding::Bind {
                    bind_inner_product_statement(self, &root, claim, transcript);
                }
                transcript.public_message(SUMCHECK_LABEL);
                let started = std::time::Instant::now();
                let reduced = sumcheck::prove(claim, rows, packed_cols, transcript)?;
                super::trace("  sumcheck", started);
                super::size_mark("query sumcheck", transcript);
                let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
                bind_mle_statement(self, &root, &reduced.point, reduced.target, transcript);
                self.prove_mle(hint, &ring_switch, reduced.target, transcript, ood)
            }
            OpeningQuery::InnerProductSum { claim } => {
                validate_sum_claim(self, claim)?;
                if statement_binding == StatementBinding::Bind {
                    bind_sum_statement(self, &root, claim, transcript);
                }
                transcript.public_message(SUMCHECK_LABEL);
                let started = std::time::Instant::now();
                let reduced = sumcheck::prove_sum(claim, rows, packed_cols, transcript)?;
                super::trace("  sumcheck (sum)", started);
                super::size_mark("query sumcheck", transcript);
                let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
                bind_mle_statement(self, &root, &reduced.point, reduced.target, transcript);
                self.prove_mle(hint, &ring_switch, reduced.target, transcript, ood)
            }
        }
    }

    /// Their `CommitScheme::verify_lin`.
    pub fn verify_lin(
        &self,
        commitment: &Root,
        query: &OpeningQuery,
        statement_binding: StatementBinding,
        transcript: &mut VerifierState<'_>,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        let native = self.native_schedule(None, query.binary_dimensions(), ood)
            .map_err(|_| VerifyError::VerificationFailed)?;
        transcript.continue_native(native).map_err(|_| VerifyError::VerificationFailed)?;
        match query {
            OpeningQuery::Mle { point, target } => {
                let ring_switch = RingSwitch::new(point, self.params.m)?;
                if statement_binding == StatementBinding::Bind {
                    bind_mle_statement(self, &commitment.0, point, *target, transcript);
                }
                self.verify_mle(commitment, &ring_switch, *target, transcript, ood)
            }
            OpeningQuery::InnerProduct { claim } => {
                validate_inner_product_claim(self, claim)?;
                if statement_binding == StatementBinding::Bind {
                    bind_inner_product_statement(self, &commitment.0, claim, transcript);
                }
                transcript.public_message(SUMCHECK_LABEL);
                let reduced = sumcheck::verify(claim, transcript)?;
                let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
                bind_mle_statement(self, &commitment.0, &reduced.point, reduced.target, transcript);
                self.verify_mle(commitment, &ring_switch, reduced.target, transcript, ood)
            }
            OpeningQuery::InnerProductSum { claim } => {
                validate_sum_claim(self, claim)?;
                if statement_binding == StatementBinding::Bind {
                    bind_sum_statement(self, &commitment.0, claim, transcript);
                }
                transcript.public_message(SUMCHECK_LABEL);
                let reduced = sumcheck::verify_sum(claim, transcript)?;
                let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
                bind_mle_statement(self, &commitment.0, &reduced.point, reduced.target, transcript);
                self.verify_mle(commitment, &ring_switch, reduced.target, transcript, ood)
            }
        }
    }

    /// [`Pcs::verify_lin`] for an already-bound factored inner-product
    /// claim with deferred row weights and `eq(col_point, ·)` column weights
    /// ([`sumcheck::verify_deferred`]): the prover runs [`Pcs::prove_lin`]
    /// on the explicit claim with [`StatementBinding::AlreadyBound`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_lin_deferred(
        &self,
        commitment: &Root,
        row_vars: usize,
        col_point: &[Gf],
        target: Gf,
        row_weight_at: impl FnOnce(&[Gf]) -> Gf,
        transcript: &mut VerifierState<'_>,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        if row_vars.checked_add(col_point.len()) != Some(self.params.m) {
            return Err(VerifyError::WeightLengthMismatch);
        }
        let native = self.native_schedule(None, Some((row_vars, col_point.len())), ood)
            .map_err(|_| VerifyError::VerificationFailed)?;
        transcript.continue_native(native).map_err(|_| VerifyError::VerificationFailed)?;
        transcript.public_message(SUMCHECK_LABEL);
        let reduced = sumcheck::verify_deferred(row_vars, col_point, target, row_weight_at, transcript)?;
        let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
        bind_mle_statement(self, &commitment.0, &reduced.point, reduced.target, transcript);
        self.verify_mle(commitment, &ring_switch, reduced.target, transcript, ood)
    }

    /// The opening of two commitments in ONE Ligerito run (the logarithmic
    /// scheme's `f` and fold bits): each claim is reduced to a packed claim
    /// under its own native schedule (sumcheck, ring switch, Round-0 batch),
    /// then `self`'s message `A` and `pcs_b`'s message `B` are opened by
    /// flock's merged recursion, `B` joining `A`'s ladder where their folded
    /// messages have the same size (`plan`). Both statements must already be
    /// bound (they are derived from the transcript).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prove_lin_pair(
        &self,
        hint_a: &FlockCommitHint,
        query_a: &OpeningQuery,
        ood_a: Option<(&[Gf], Gf)>,
        pcs_b: &Pcs,
        hint_b: &FlockCommitHint,
        query_b: &OpeningQuery,
        ood_b: Option<(&[Gf], Gf)>,
        plan: &MergePlan,
        transcript: &mut ProverState,
    ) -> Result<PairSizes, ProveError> {
        self.prove_lin_pair_rows(
            hint_a,
            hint_a.rows(),
            hint_a.packed_cols(),
            query_a,
            ood_a,
            pcs_b,
            hint_b,
            query_b,
            ood_b,
            plan,
            transcript,
        )
    }

    /// [`Pcs::prove_lin_pair`] with `A`'s committed bits presented in its
    /// query's shape, as [`Pcs::prove_lin_rows`] takes them (a virtual
    /// opening passes them as the one row of a single-column claim).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prove_lin_pair_rows(
        &self,
        hint_a: &FlockCommitHint,
        rows_a: &[Vec<u64>],
        packed_cols_a: &[Vec<u64>],
        query_a: &OpeningQuery,
        ood_a: Option<(&[Gf], Gf)>,
        pcs_b: &Pcs,
        hint_b: &FlockCommitHint,
        query_b: &OpeningQuery,
        ood_b: Option<(&[Gf], Gf)>,
        plan: &MergePlan,
        transcript: &mut ProverState,
    ) -> Result<PairSizes, ProveError> {
        // A grinding work plan is derived for one ladder; the merged chain
        // has none, so a planned opener cannot take this path. Nor can a
        // BEEP ladder: the merged recursion is Flock's.
        if self.flock_plan.is_some() || pcs_b.flock_plan.is_some() || self.beep || pcs_b.beep {
            return Err(ProveError::Internal);
        }
        if !self.plan_matches(pcs_b, plan) {
            return Err(ProveError::Internal);
        }
        let start = transcript.written();
        let (basis_a, target_a) =
            self.reduce_to_packed_rows(hint_a, rows_a, packed_cols_a, query_a, transcript, ood_a)?;
        let after_a = transcript.written();
        let (basis_b, target_b) = pcs_b.reduce_to_packed(hint_b, query_b, transcript, ood_b)?;
        let after_b = transcript.written();
        let started = std::time::Instant::now();
        let data_a = hint_a.flock_prover_data();
        let data_b = hint_b.flock_prover_data();
        let raw = ProverChallenger::new_ligerito(transcript, target_a);
        let mut challenger = AtomicChallenger::new(raw, None);
        let (ligerito, branch) = recursive_prover_with_basis_merged(
            &plan.prover_config,
            hint_a.packed_message().to_vec(),
            basis_a,
            target_a,
            &data_a.codeword,
            &data_a.merkle_tree,
            MergeBranchProver {
                packed_witness: std::borrow::Cow::Borrowed(hint_b.packed_message()),
                b_initial: basis_b,
                target: target_b,
                codeword: &data_b.codeword,
                tree: &data_b.merkle_tree,
                level0: plan.branch,
                merge_iter: plan.merge_iter,
            },
            &mut challenger,
        );
        if !challenger.finish() {
            return Err(ProveError::Internal);
        }
        super::trace("  ligerito (merged)", started);
        write_opening_proof(&ligerito, transcript)?;
        let after_chain = transcript.written();
        write_branch_proof(&branch, transcript)?;
        let end = transcript.written();
        let between = |from: (usize, usize), to: (usize, usize)| (to.0 - from.0, to.1 - from.1);
        Ok(PairSizes {
            reduce_a: between(start, after_a),
            reduce_b: between(after_a, after_b),
            chain: between(after_b, after_chain),
            branch: between(after_chain, end),
        })
    }

    /// The verifier of [`Pcs::prove_lin_pair`], `A`'s claim factored with
    /// deferred row weights and `eq(col_point, ·)` columns (as
    /// [`Pcs::verify_lin_deferred`]), `B`'s an explicit query.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_lin_pair_deferred(
        &self,
        root_a: &Root,
        row_vars_a: usize,
        col_point_a: &[Gf],
        target_a: Gf,
        row_weight_at: impl FnOnce(&[Gf]) -> Gf,
        ood_a: Option<(&[Gf], Gf)>,
        pcs_b: &Pcs,
        root_b: &Root,
        query_b: &OpeningQuery,
        ood_b: Option<(&[Gf], Gf)>,
        plan: &MergePlan,
        transcript: &mut VerifierState<'_>,
    ) -> Result<(), VerifyError> {
        if self.flock_plan.is_some() || pcs_b.flock_plan.is_some() || self.beep || pcs_b.beep {
            return Err(VerifyError::Internal);
        }
        if !self.plan_matches(pcs_b, plan) {
            return Err(VerifyError::Internal);
        }
        // A: the deferred inner-product sumcheck, then its ring switch.
        if row_vars_a.checked_add(col_point_a.len()) != Some(self.params.m) {
            return Err(VerifyError::WeightLengthMismatch);
        }
        let native = self.native_schedule(None, Some((row_vars_a, col_point_a.len())), ood_a.map(OodClaim::from))
            .map_err(|_| VerifyError::VerificationFailed)?;
        transcript.continue_native(native).map_err(|_| VerifyError::VerificationFailed)?;
        transcript.public_message(SUMCHECK_LABEL);
        let reduced_a =
            sumcheck::verify_deferred(row_vars_a, col_point_a, target_a, row_weight_at, transcript)?;
        let rs_a = RingSwitch::new(&reduced_a.point, self.params.m)?;
        bind_mle_statement(self, &root_a.0, &reduced_a.point, reduced_a.target, transcript);
        let state_a = self.ring_switch_state(&rs_a, reduced_a.target, transcript, ood_a)?;
        transcript.finish_native().map_err(|_| VerifyError::VerificationFailed)?;
        transcript.end_native().map_err(|_| VerifyError::VerificationFailed)?;
        let log_n_a = rs_a.suffix_dimension();
        self.verify_pair_tail(root_a, log_n_a, state_a, pcs_b, root_b, query_b, ood_b, plan, transcript)
    }

    /// The verifier of [`Pcs::prove_lin_pair_rows`] with an explicit query
    /// for `A` too (a virtual opening's transposed weights).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_lin_pair(
        &self,
        root_a: &Root,
        query_a: &OpeningQuery,
        ood_a: Option<(&[Gf], Gf)>,
        pcs_b: &Pcs,
        root_b: &Root,
        query_b: &OpeningQuery,
        ood_b: Option<(&[Gf], Gf)>,
        plan: &MergePlan,
        transcript: &mut VerifierState<'_>,
    ) -> Result<(), VerifyError> {
        if self.flock_plan.is_some() || pcs_b.flock_plan.is_some() || self.beep || pcs_b.beep {
            return Err(VerifyError::Internal);
        }
        if !self.plan_matches(pcs_b, plan) {
            return Err(VerifyError::Internal);
        }
        let reduced_a = self.verify_query_sumcheck(query_a, ood_a, transcript)?;
        let rs_a = RingSwitch::new(&reduced_a.point, self.params.m)?;
        bind_mle_statement(self, &root_a.0, &reduced_a.point, reduced_a.target, transcript);
        let state_a = self.ring_switch_state(&rs_a, reduced_a.target, transcript, ood_a)?;
        transcript.finish_native().map_err(|_| VerifyError::VerificationFailed)?;
        transcript.end_native().map_err(|_| VerifyError::VerificationFailed)?;
        let log_n_a = rs_a.suffix_dimension();
        self.verify_pair_tail(root_a, log_n_a, state_a, pcs_b, root_b, query_b, ood_b, plan, transcript)
    }

    /// An explicit query's sumcheck under its own native schedule (left open
    /// for the ring switch).
    fn verify_query_sumcheck(
        &self,
        query: &OpeningQuery,
        ood: Option<(&[Gf], Gf)>,
        transcript: &mut VerifierState<'_>,
    ) -> Result<sumcheck::MleClaim, VerifyError> {
        match query {
            OpeningQuery::InnerProduct { claim } => {
                validate_inner_product_claim(self, claim)?;
                let native = self.native_schedule(None, query.binary_dimensions(), ood.map(OodClaim::from))
                    .map_err(|_| VerifyError::VerificationFailed)?;
                transcript.continue_native(native).map_err(|_| VerifyError::VerificationFailed)?;
                transcript.public_message(SUMCHECK_LABEL);
                sumcheck::verify(claim, transcript)
            }
            OpeningQuery::InnerProductSum { claim } => {
                validate_sum_claim(self, claim)?;
                let native = self.native_schedule(None, query.binary_dimensions(), ood.map(OodClaim::from))
                    .map_err(|_| VerifyError::VerificationFailed)?;
                transcript.continue_native(native).map_err(|_| VerifyError::VerificationFailed)?;
                transcript.public_message(SUMCHECK_LABEL);
                sumcheck::verify_sum(claim, transcript)
            }
            OpeningQuery::Mle { .. } => Err(VerifyError::Internal),
        }
    }

    /// `B`'s reduction and the merged Ligerito run, after `A`'s reduction
    /// (`state_a`, `log_n_a`).
    #[allow(clippy::too_many_arguments)]
    fn verify_pair_tail(
        &self,
        root_a: &Root,
        log_n_a: usize,
        state_a: RingState,
        pcs_b: &Pcs,
        root_b: &Root,
        query_b: &OpeningQuery,
        ood_b: Option<(&[Gf], Gf)>,
        plan: &MergePlan,
        transcript: &mut VerifierState<'_>,
    ) -> Result<(), VerifyError> {
        // B: its query's sumcheck, then its ring switch.
        let reduced_b = pcs_b.verify_query_sumcheck(query_b, ood_b, transcript)?;
        let rs_b = RingSwitch::new(&reduced_b.point, pcs_b.params.m)?;
        bind_mle_statement(pcs_b, &root_b.0, &reduced_b.point, reduced_b.target, transcript);
        let state_b = pcs_b.ring_switch_state(&rs_b, reduced_b.target, transcript, ood_b)?;
        transcript.finish_native().map_err(|_| VerifyError::VerificationFailed)?;
        transcript.end_native().map_err(|_| VerifyError::VerificationFailed)?;

        // One Ligerito run over both trees.
        let proof = read_opening_proof(transcript)?;
        let branch = read_branch_proof(transcript)?;
        let vc = &plan.verifier_config;
        let r = vc.recursive_steps;
        if proof.initial_root != root_a.0
            || proof.recursive_roots.len() != r
            || proof.recursive_proofs.len() + 1 != r
            || proof.final_proof.yr.len() != checked_pow2(plan.final_log_n).ok_or(VerifyError::Internal)?
        {
            return Err(VerifyError::VerificationFailed);
        }
        let log_n_b = rs_b.suffix_dimension();
        let raw = VerifierChallenger::new_ligerito(transcript, state_a.packed_target);
        let mut challenger = AtomicChallenger::new(raw, None);
        let valid = recursive_verifier_with_basis_merged(
            vc,
            &proof,
            &branch,
            log_n_a,
            state_a.packed_target,
            &root_a.0,
            |ris: &[Gf], yr_log_n: usize| state_a.evaluate(ris, yr_log_n),
            MergeBranchVerifier {
                log_n: log_n_b,
                target: state_b.packed_target,
                root: &root_b.0,
                level0: plan.branch,
                merge_iter: plan.merge_iter,
                eval_b_residual: |ris: &[Gf], yr_log_n: usize| state_b.evaluate(ris, yr_log_n),
            },
            &mut challenger,
        );
        if !challenger.finish() {
            return Err(VerifyError::MalformedProof);
        }
        if !valid {
            return Err(VerifyError::VerificationFailed);
        }
        Ok(())
    }

    /// Whether `plan` runs the level 0 each commitment was made under:
    /// `self`'s (rate, interleaving, queries, both grindings) for the chain,
    /// `pcs_b`'s for the branch, one Merkle hash for both trees. The plan's
    /// later levels are the caller's (bound with its statement).
    fn plan_matches(&self, pcs_b: &Pcs, plan: &MergePlan) -> bool {
        let level_0 = |config: &VerifierConfig| {
            (
                config.initial_k,
                config.log_inv_rates.first().copied(),
                config.queries.first().copied(),
                config.grinding_bits.first().copied(),
                config.fold_grinding_bits.first().copied().unwrap_or(0),
            )
        };
        let (a, b, chain) = (&self.verifier_config, &pcs_b.verifier_config, &plan.verifier_config);
        let branch = (
            plan.branch.initial_k,
            Some(plan.branch.log_inv_rate),
            Some(plan.branch.queries),
            Some(plan.branch.grinding_bits),
            plan.branch.fold_grinding_bits,
        );
        level_0(chain) == level_0(a)
            && branch == level_0(b)
            && chain.merkle_hash == a.merkle_hash
            && plan.prover_config.merkle_hash == a.merkle_hash
            && b.merkle_hash == a.merkle_hash
            && self.prover_config.merkle_hash == pcs_b.prover_config.merkle_hash
    }

    /// The prover's part of an opening up to Ligerito: the query's sumcheck
    /// (statement already bound), the ring switch and the Round-0 batch,
    /// under its own native schedule (closed on return). Returns the packed
    /// basis and target.
    fn reduce_to_packed(
        &self,
        hint: &FlockCommitHint,
        query: &OpeningQuery,
        transcript: &mut ProverState,
        ood: Option<(&[Gf], Gf)>,
    ) -> Result<(Vec<Gf>, Gf), ProveError> {
        self.reduce_to_packed_rows(hint, hint.rows(), hint.packed_cols(), query, transcript, ood)
    }

    /// [`Pcs::reduce_to_packed`] with the committed bits presented in the
    /// query's shape (see [`Pcs::prove_lin_rows`]).
    fn reduce_to_packed_rows(
        &self,
        hint: &FlockCommitHint,
        rows: &[Vec<u64>],
        packed_cols: &[Vec<u64>],
        query: &OpeningQuery,
        transcript: &mut ProverState,
        ood: Option<(&[Gf], Gf)>,
    ) -> Result<(Vec<Gf>, Gf), ProveError> {
        if hint.packed_message().len() != self.packed_len {
            return Err(ProveError::PackedWitnessLengthMismatch);
        }
        validate_prover_data(self, hint)?;
        let root = *hint.root();
        let native = self.native_schedule(None, query.binary_dimensions(), ood.map(OodClaim::from))
            .map_err(|_| ProveError::InvalidClaim)?;
        transcript.continue_native(native).map_err(|_| ProveError::InvalidClaim)?;
        let started = std::time::Instant::now();
        let reduced = match query {
            OpeningQuery::InnerProduct { claim } => {
                validate_inner_product_claim(self, claim)?;
                transcript.public_message(SUMCHECK_LABEL);
                sumcheck::prove(claim, rows, packed_cols, transcript)?
            }
            OpeningQuery::InnerProductSum { claim } => {
                validate_sum_claim(self, claim)?;
                transcript.public_message(SUMCHECK_LABEL);
                sumcheck::prove_sum(claim, rows, packed_cols, transcript)?
            }
            OpeningQuery::Mle { .. } => return Err(ProveError::Internal),
        };
        super::trace("  sumcheck", started);
        let ring_switch = RingSwitch::new(&reduced.point, self.params.m)?;
        bind_mle_statement(self, &root, &reduced.point, reduced.target, transcript);
        let started = std::time::Instant::now();
        let (basis, target) = self.ring_switch_basis(hint, &ring_switch, reduced.target, transcript, ood)?;
        super::trace("  ring switch", started);
        transcript.finish_native().map_err(|_| ProveError::Internal)?;
        transcript.end_native().map_err(|_| ProveError::Internal)?;
        Ok((basis, target))
    }

    /// [`Pcs::prove_mle`] up to Ligerito: the 128 ring-switch claims, the
    /// seven batching challenges, the packed basis and target, the caller's
    /// Round-0 claim batched in.
    fn ring_switch_basis(
        &self,
        hint: &FlockCommitHint,
        ring_switch: &RingSwitch<'_>,
        target: Gf,
        transcript: &mut ProverState,
        ood: Option<(&[Gf], Gf)>,
    ) -> Result<(Vec<Gf>, Gf), ProveError> {
        let packed = hint.packed_message();
        let (prefix_tensor, suffix_tensor) = build_eq_split(ring_switch.point, LOG_PACKING);
        if suffix_tensor.len() != packed.len() {
            return Err(ProveError::PackedWitnessLengthMismatch);
        }
        let claims = fold_1b_rows_naive(packed, &suffix_tensor);
        let claims: [Gf; CLAIM_COUNT] = claims
            .try_into()
            .map_err(|_: Vec<Gf>| ProveError::Internal)?;
        if claim_check(&prefix_tensor, &claims) != target {
            return Err(ProveError::InvalidClaim);
        }
        transcript.public_message(MLE_CLAIMS_LABEL);
        transcript.prover_message(&claims);
        transcript.public_message(CHALLENGES_LABEL);
        let batching_point = transcript.native_array::<LOG_PACKING>(Stage::RingBatch);
        let batching_weights = build_eq(&batching_point);
        let mut packed_target = batch_claims(&claims, &batching_weights);
        let mut packed_basis = fold_b128_elems(&suffix_tensor, &batching_weights);
        if let Some((point, y)) = ood {
            if point.len() != ring_switch.suffix_dimension() {
                return Err(ProveError::Internal);
            }
            bind_ood_claim(transcript, point, y);
            let eta = transcript.native_scalar(Stage::OodBatch);
            add_ood_basis(&mut packed_basis, packed, point, eta, None);
            packed_target = packed_target + eta * y;
        }
        Ok((packed_basis, packed_target))
    }

    /// [`Pcs::verify_mle`] up to Ligerito: reads and checks the ring-switch
    /// claims, draws the batching point and the Round-0 batch, and keeps what
    /// the residual basis evaluation needs.
    fn ring_switch_state(
        &self,
        ring_switch: &RingSwitch<'_>,
        target: Gf,
        transcript: &mut VerifierState<'_>,
        ood: Option<(&[Gf], Gf)>,
    ) -> Result<RingState, VerifyError> {
        transcript.public_message(MLE_CLAIMS_LABEL);
        let claims = transcript
            .prover_message::<[Gf; CLAIM_COUNT]>()
            .map_err(|_| VerifyError::MalformedProof)?;
        let prefix_tensor = build_eq(&ring_switch.point[..LOG_PACKING]);
        if claim_check(&prefix_tensor, &claims) != target {
            return Err(VerifyError::VerificationFailed);
        }
        transcript.public_message(CHALLENGES_LABEL);
        let batching_point = transcript.native_array::<LOG_PACKING>(Stage::RingBatch)
            .map_err(|_| VerifyError::MalformedProof)?;
        let batching_weights = build_eq(&batching_point);
        let mut packed_target = batch_claims(&claims, &batching_weights);
        let suffix_point = ring_switch.point[LOG_PACKING..].to_vec();
        let ood = match ood {
            Some((point, y)) => {
                if point.len() != ring_switch.suffix_dimension() {
                    return Err(VerifyError::VerificationFailed);
                }
                bind_ood_claim(transcript, point, y);
                let eta = transcript.native_scalar(Stage::OodBatch)
                    .map_err(|_| VerifyError::MalformedProof)?;
                packed_target = packed_target + eta * y;
                Some((point.to_vec(), eta))
            }
            None => None,
        };
        Ok(RingState { suffix_point, batching_weights, packed_target, ood })
    }

    /// The draws flock's Ligerito verifier makes after the last level's
    /// queries (that level's `α` vector and `β`) and its prover never does:
    /// harmless at the end of a proof, they would desynchronise a protocol
    /// that keeps using the transcript after an opening, so such a protocol's
    /// prover replays them here.
    pub(crate) fn replay_verifier_tail(&self, transcript: &mut ProverState) {
        let queries = self.verifier_config.queries.last().copied().unwrap_or(0);
        let n = if queries <= 1 { 0 } else { (queries - 1).ilog2() as usize + 1 };
        transcript.public_message(VECTOR_SQUEEZE_TAG);
        transcript.public_message(&(n as u64));
        for _ in 0..n {
            let _: Gf = transcript.verifier_message();
        }
        let _: Gf = transcript.verifier_message();
    }

    /// Whether a BEEP ladder's Round-0 claim has the shape level 0 draws:
    /// its points (each of `vars` coordinates) and the answers to the first
    /// of them.
    fn deep_claim_fits(&self, claim: &DeepRoundClaim, vars: usize) -> bool {
        beep::level0_points(&self.verifier_config).is_some_and(|(drawn, answered)| {
            claim.points.len() == drawn
                && claim.answers.len() == answered
                && claim.points.iter().all(|point| point.len() == vars)
        })
    }

    /// Their `prove_mle`: the 128 ring-switch claims, seven batching
    /// challenges, the dense packed basis, then Ligerito. The suffix eq
    /// table that the claims and the basis are folded against stays split
    /// in two factors ([`SuffixEq`]), and the claims are read off the
    /// hint's packed columns when it has them ([`claims_from_columns`]).
    fn prove_mle(
        &self,
        hint: &FlockCommitHint,
        ring_switch: &RingSwitch<'_>,
        target: Gf,
        transcript: &mut ProverState,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        let started_rs = std::time::Instant::now();
        let packed = hint.packed_message();
        let ring_wide = self.params.m >= wide_from::RING_SWITCH_BITS;
        let prefix_tensor = build_eq(&ring_switch.point[..LOG_PACKING]);
        let suffix_point = &ring_switch.point[LOG_PACKING..];
        if Some(packed.len()) != 1usize.checked_shl(suffix_point.len() as u32) {
            return Err(ProveError::PackedWitnessLengthMismatch);
        }
        // The claims `s_v[u] = Σ_j eq(j, suffix)·bit_u(P[j])`: from the
        // hint's packed columns when it has built them (an opening of the
        // committed grid has, for its sumcheck) and the grid has columns
        // enough, from flock's fold of the packed message otherwise.
        let layout = hint.row_layout();
        let columns = hint.packed_cols_if_built().filter(|_| {
            layout.col_vars >= CLAIMS_FROM_COLUMNS_MIN_COL_VARS
                && layout.row_vars >= LOG_PACKING
                && layout.row_vars + layout.col_vars == self.params.m
        });
        let (suffix, claims): (SuffixEq, [Gf; CLAIM_COUNT]) = match columns {
            Some(columns) => {
                let (eq_rows, eq_cols) =
                    build_eq_split(suffix_point, layout.row_vars - LOG_PACKING);
                let claims = claims_from_columns(layout, columns, &eq_rows, &eq_cols, ring_wide);
                (SuffixEq { lo: eq_rows, hi: eq_cols }, claims)
            }
            // A suffix too short for flock's split fold (a small second
            // commitment of the logarithmic scheme, opened in a run of its
            // own): the table stays whole, as the high factor of a split
            // after no variable, and the claims are flock's fold against it.
            None if suffix_point.len() < SPLIT_MIN_VARS => {
                let (lo, hi) = build_eq_split(suffix_point, 0);
                let claims = fold_1b_rows_naive(packed, &hi)
                    .try_into()
                    .map_err(|_: Vec<Gf>| ProveError::Internal)?;
                (SuffixEq { lo, hi }, claims)
            }
            None => {
                let suffix = SuffixEq::new(suffix_point);
                let SuffixEq { lo, hi } = &suffix;
                let claims = wide_if(ring_wide, || {
                    fold_1b_rows_split(packed, lo, hi, &PaddingSpec::dense(self.params.m))
                });
                let claims = claims
                    .try_into()
                    .map_err(|_: Vec<Gf>| ProveError::Internal)?;
                (suffix, claims)
            }
        };
        if claim_check(&prefix_tensor, &claims) != target {
            return Err(ProveError::InvalidClaim);
        }

        // write_claims
        transcript.public_message(MLE_CLAIMS_LABEL);
        transcript.prover_message(&claims);
        transcript.public_message(CHALLENGES_LABEL);
        let batching_point = transcript.native_array::<LOG_PACKING>(Stage::RingBatch);

        // reduce_dense
        let batching_weights = build_eq(&batching_point);
        let mut packed_target = batch_claims(&claims, &batching_weights);

        if self.extension {
            // The GF(2^256) opening takes the dense basis: flock's split
            // fold of the two suffix factors, which is its fold of the full
            // suffix table entry for entry (a table entry is the product of
            // its two factors, exactly).
            let SuffixEq { lo, hi } = &suffix;
            let packed_basis = fold_b128_elems_split(lo, hi, &batching_weights);
            return self.prove_mle_ext(hint, ring_switch, packed_basis, packed_target, transcript, ood, started_rs);
        }

        // A BEEP ladder's Round-0 claim is level 0's DEEP samples: the
        // opening binds it and its folds carry it. Such a ladder takes no
        // other claim, and no other ladder takes this one.
        let deep = match ood {
            Some(OodClaim::Deep(claim)) => Some(claim),
            _ => None,
        };
        if self.beep != deep.is_some() {
            return Err(ProveError::Internal);
        }
        if let Some(claim) = deep {
            if !self.deep_claim_fits(claim, ring_switch.suffix_dimension()) || claim.lanes.is_none()
            {
                return Err(ProveError::Internal);
            }
            bind_deep_claim(transcript, claim);
        }
        // The caller's Round-0 claim joins the batch: `η_ood·eq(·, point)`
        // into the basis, `η_ood·y` into the target. The basis enters no
        // transcript, so it can be built once `η_ood` is drawn.
        let ood = match ood.filter(|claim| claim.batched()) {
            Some(claim) => {
                let (point, y) = claim.base().ok_or(ProveError::Internal)?;
                if point.len() != ring_switch.suffix_dimension() {
                    return Err(ProveError::Internal);
                }
                bind_ood_claim(transcript, point, y);
                let eta = transcript.native_scalar(Stage::OodBatch);
                packed_target = packed_target + eta * y;
                Some((point, eta))
            }
            None => None,
        };
        // With the suffix table split, one pass builds the basis block by
        // block, adds the out-of-domain term to each block and, while the
        // block is in cache, accumulates Ligerito's first round message over
        // it and the packed message, which Ligerito then takes instead of
        // reading both vectors again. Ligerito's second round coefficients,
        // which it could take too, are left to it: here they would double
        // the pass's products, which at n = 28 cost more than the pass they
        // save on one thread, as much on six and 0.3 ms less on 18.
        let SuffixEq { lo, hi } = &suffix;
        let n_lo = lo.len().ilog2() as usize;
        let add = ood.map(|(point, eta)| ood_basis_factors(point, n_lo, eta));
        let add = add.as_ref().map(|(add_lo, add_hi)| (&add_lo[..], &add_hi[..]));
        let witness = lo.len().is_multiple_of(2).then_some(packed);
        let (packed_basis, round0) = wide_if(ring_wide, || {
            fold_b128_elems_split_fused(lo, hi, &batching_weights, add, witness)
        });
        debug_assert_eq!(packed_basis.len(), suffix.len());

        super::trace("  ring switch", started_rs);
        super::size_mark("ring switch", transcript);

        // ReducedProver::prove
        let started_lig = std::time::Instant::now();
        let data = hint.flock_prover_data();
        transcript.finish_native().map_err(|_| ProveError::Internal)?;
        if let Some(claim) = deep {
            let raw = ProverChallenger::new_ligerito_beep(transcript, packed_target);
            let mut challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
            let first_msg = round0.map(|(u_0, u_2)| SumcheckMessage { u_0, u_2 });
            let early = beep::EarlySamples {
                claim: beep::EarlyClaim {
                    points: &claim.points,
                    answers: &claim.answers,
                },
                lanes: claim.lanes.as_deref().ok_or(ProveError::Internal)?,
            };
            let ligerito = recursive_prover_with_basis_beep(
                &self.prover_config,
                packed,
                packed_basis,
                packed_target,
                &data.codeword,
                &data.merkle_tree,
                first_msg,
                Some(early),
                &mut challenger,
            );
            if !challenger.finish() {
                return Err(ProveError::Internal);
            }
            super::trace("  ligerito", started_lig);
            super::size_mark("ligerito echo", transcript);
            // The challenger wrote every DEEP value into the transcript as
            // the prover sent it, and the verifier reads them there
            // (`Challenger::receive_f128`): the hint does not repeat them.
            let mut ligerito = ligerito;
            ligerito.ood_values = Vec::new();
            write_opening_proof(&ligerito, transcript)?;
            super::size_mark("ligerito proof", transcript);
            return Ok(());
        }
        let raw = ProverChallenger::new_ligerito(transcript, packed_target);
        let mut challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
        // Ligerito reads the committed message in place: its prover folds
        // into buffers of its own and never writes the level-0 message.
        let ligerito = match round0 {
            Some(round0_uv) => recursive_prover_with_basis_precomputed_round0(
                &self.prover_config,
                packed,
                packed_basis,
                packed_target,
                &data.codeword,
                &data.merkle_tree,
                round0_uv,
                None,
                &mut challenger,
            ),
            None => recursive_prover_with_basis(
                &self.prover_config,
                packed,
                packed_basis,
                packed_target,
                &data.codeword,
                &data.merkle_tree,
                &mut challenger,
            ),
        };
        if !challenger.finish() {
            return Err(ProveError::Internal);
        }
        super::trace("  ligerito", started_lig);
        super::size_mark("ligerito echo", transcript);
        write_opening_proof(&ligerito, transcript)?;
        super::size_mark("ligerito proof", transcript);
        Ok(())
    }

    /// Their `verify_mle`.
    fn verify_mle(
        &self,
        commitment: &Root,
        ring_switch: &RingSwitch<'_>,
        target: Gf,
        transcript: &mut VerifierState<'_>,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        if self.extension {
            return self.verify_mle_ext(commitment, ring_switch, target, transcript, ood);
        }
        let proof = read_opening_proof(transcript)?;
        if self.beep {
            validate_ligerito_proof_shape_beep(
                &proof,
                &self.verifier_config,
                self.final_log_n,
                &commitment.0,
            )?;
        } else {
            validate_ligerito_proof_shape(
                &proof,
                &self.verifier_config,
                self.final_log_n,
                &commitment.0,
            )?;
        }

        // read_claims
        transcript.public_message(MLE_CLAIMS_LABEL);
        let claims = transcript
            .prover_message::<[Gf; CLAIM_COUNT]>()
            .map_err(|_| VerifyError::MalformedProof)?;

        // target_matches
        let prefix_tensor = build_eq(&ring_switch.point[..LOG_PACKING]);
        if claim_check(&prefix_tensor, &claims) != target {
            return Err(VerifyError::VerificationFailed);
        }
        transcript.public_message(CHALLENGES_LABEL);
        let batching_point = transcript.native_array::<LOG_PACKING>(Stage::RingBatch)
            .map_err(|_| VerifyError::MalformedProof)?;

        // reduce_succinct
        let batching_weights = build_eq(&batching_point);
        let mut packed_target = batch_claims(&claims, &batching_weights);
        let suffix_point = &ring_switch.point[LOG_PACKING..];
        // A BEEP ladder's Round-0 claim (level 0's DEEP samples), bound as
        // the prover binds it; such a ladder takes no other claim.
        let deep = match ood {
            Some(OodClaim::Deep(claim)) => Some(claim),
            _ => None,
        };
        if self.beep != deep.is_some() {
            return Err(VerifyError::VerificationFailed);
        }
        if let Some(claim) = deep {
            if !self.deep_claim_fits(claim, ring_switch.suffix_dimension()) {
                return Err(VerifyError::VerificationFailed);
            }
            bind_deep_claim(transcript, claim);
        }
        let ood = match ood.filter(|claim| claim.batched()) {
            Some(claim) => {
                let (point, y) = claim.base().ok_or(VerifyError::VerificationFailed)?;
                if point.len() != ring_switch.suffix_dimension() {
                    return Err(VerifyError::VerificationFailed);
                }
                bind_ood_claim(transcript, point, y);
                let eta = transcript.native_scalar(Stage::OodBatch)
                    .map_err(|_| VerifyError::MalformedProof)?;
                packed_target = packed_target + eta * y;
                Some((point, eta))
            }
            None => None,
        };
        let evaluate_basis = |ris: &[Gf], yr_log_n: usize| -> Vec<Gf> {
            if yr_log_n > 32 || ris.len().checked_add(yr_log_n) != Some(suffix_point.len()) {
                return Vec::new();
            }
            let Some(yr_len) = 1usize.checked_shl(yr_log_n as u32) else {
                return Vec::new();
            };
            let prefix = eval_rs_eq_prefix(suffix_point, ris);
            let suffix = &suffix_point[ris.len()..];
            let mut out: Vec<Gf> = (0..yr_len)
                .map(|y| {
                    eval_rs_eq_finish_from_prefix_binary_q(&prefix, suffix, y as u32, &batching_weights)
                })
                .collect();
            if let Some((point, eta)) = ood {
                for (slot, term) in out.iter_mut().zip(ood_residual_evals(ris, yr_log_n, point, eta)) {
                    *slot = *slot + term;
                }
            }
            out
        };

        // verify_succinct
        transcript.finish_native().map_err(|_| VerifyError::VerificationFailed)?;
        let valid;
        let mut challenger;
        if let Some(claim) = deep {
            let raw = VerifierChallenger::new_ligerito_beep(transcript, packed_target);
            challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
            valid = recursive_verifier_with_basis_succinct_beep(
                &self.verifier_config,
                &proof,
                ring_switch.suffix_dimension(),
                packed_target,
                &commitment.0,
                Some(beep::EarlyClaim {
                    points: &claim.points,
                    answers: &claim.answers,
                }),
                evaluate_basis,
                &mut challenger,
            );
        } else {
            let raw = VerifierChallenger::new_ligerito(transcript, packed_target);
            challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
            valid = recursive_verifier_with_basis_succinct(
                &self.verifier_config,
                &proof,
                ring_switch.suffix_dimension(),
                packed_target,
                &commitment.0,
                evaluate_basis,
                &mut challenger,
            );
        }
        if !challenger.finish() {
            return Err(VerifyError::MalformedProof);
        }
        if !valid {
            return Err(VerifyError::VerificationFailed);
        }
        Ok(())
    }
}

impl Pcs {
    /// [`Self::prove_mle`]'s opening with the Ligerito challenges in
    /// GF(2^256): the batched packed basis and target are lifted to the
    /// extension, the Round-0 claim (over the extension) joins them, and
    /// [`recursive_prover_with_basis_ext`] opens the same level-0 codeword.
    #[allow(clippy::too_many_arguments)]
    fn prove_mle_ext(
        &self,
        hint: &FlockCommitHint,
        ring_switch: &RingSwitch<'_>,
        packed_basis: Vec<Gf>,
        packed_target: Gf,
        transcript: &mut ProverState,
        ood: Option<OodClaim<'_>>,
        started_rs: std::time::Instant,
    ) -> Result<(), ProveError> {
        let packed = hint.packed_message();
        let mut basis: Vec<Gf256> = packed_basis.into_iter().map(Gf256::from_base).collect();
        let mut target = Gf256::from_base(packed_target);
        if let Some(claim) = ood {
            let OodClaim::Ext(point, y) = claim else {
                return Err(ProveError::Internal);
            };
            if point.len() != ring_switch.suffix_dimension() {
                return Err(ProveError::Internal);
            }
            bind_ood_claim_ext(transcript, point, y);
            let eta = transcript.native_scalar(Stage::OodBatch);
            add_ood_basis_ext(&mut basis, point, eta);
            target += y.mul_base(eta);
        }
        super::trace("  ring switch", started_rs);
        super::size_mark("ring switch", transcript);

        let started_lig = std::time::Instant::now();
        let data = hint.flock_prover_data();
        transcript.finish_native().map_err(|_| ProveError::Internal)?;
        let raw = ProverChallenger::new_ligerito_ext(transcript, target);
        let mut challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
        let ligerito = recursive_prover_with_basis_ext(
            &self.prover_config,
            packed,
            basis,
            target,
            &data.codeword,
            &data.merkle_tree,
            &mut challenger,
        );
        if !challenger.finish() {
            return Err(ProveError::Internal);
        }
        super::trace("  ligerito", started_lig);
        super::size_mark("ligerito echo", transcript);
        write_opening_proof_ext(&ligerito, transcript)?;
        super::size_mark("ligerito proof", transcript);
        Ok(())
    }

    /// [`Self::verify_mle`] for [`Self::prove_mle_ext`]: the ring switch as
    /// usual, then the residual basis over the extension (the ring-switch
    /// tensor at an extension point, [`eval_rs_eq_prefix_ext`], plus the
    /// Round-0 term).
    fn verify_mle_ext(
        &self,
        commitment: &Root,
        ring_switch: &RingSwitch<'_>,
        target: Gf,
        transcript: &mut VerifierState<'_>,
        ood: Option<OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        let proof = read_opening_proof_ext(transcript)?;
        validate_ligerito_proof_shape_ext(&proof, &self.verifier_config, self.final_log_n, &commitment.0)?;
        let state = self.ring_switch_state(ring_switch, target, transcript, None)?;
        let mut packed_target = Gf256::from_base(state.packed_target);
        let ood = match ood {
            None => None,
            Some(OodClaim::Deep(..)) => return Err(VerifyError::VerificationFailed),
            Some(OodClaim::Ext(point, y)) => {
                if point.len() != ring_switch.suffix_dimension() {
                    return Err(VerifyError::VerificationFailed);
                }
                bind_ood_claim_ext(transcript, point, y);
                let eta = transcript
                    .native_scalar(Stage::OodBatch)
                    .map_err(|_| VerifyError::MalformedProof)?;
                packed_target += y.mul_base(eta);
                Some((point, eta))
            }
            Some(OodClaim::Base(..)) => return Err(VerifyError::VerificationFailed),
        };
        let suffix_point = &state.suffix_point;
        let batching_weights = &state.batching_weights;
        let evaluate_basis = |ris: &[Gf256], yr_log_n: usize| -> Vec<Gf256> {
            if yr_log_n > 32 || ris.len().checked_add(yr_log_n) != Some(suffix_point.len()) {
                return Vec::new();
            }
            let Some(yr_len) = 1usize.checked_shl(yr_log_n as u32) else {
                return Vec::new();
            };
            let (t0, t1) = eval_rs_eq_prefix_ext(suffix_point, ris);
            let suffix = &suffix_point[ris.len()..];
            let mut out: Vec<Gf256> = (0..yr_len)
                .map(|y| {
                    Gf256::new(
                        eval_rs_eq_finish_from_prefix_binary_q(&t0, suffix, y as u32, batching_weights),
                        eval_rs_eq_finish_from_prefix_binary_q(&t1, suffix, y as u32, batching_weights),
                    )
                })
                .collect();
            if let Some((point, eta)) = ood {
                for (slot, term) in out.iter_mut().zip(ood_residual_evals_ext(ris, yr_log_n, point, eta)) {
                    *slot += term;
                }
            }
            out
        };

        transcript.finish_native().map_err(|_| VerifyError::VerificationFailed)?;
        let raw = VerifierChallenger::new_ligerito_ext(transcript, packed_target);
        let mut challenger = AtomicChallenger::new(raw, self.flock_plan.as_deref());
        let valid = recursive_verifier_with_basis_succinct_ext(
            &self.verifier_config,
            &proof,
            ring_switch.suffix_dimension(),
            packed_target,
            &commitment.0,
            evaluate_basis,
            &mut challenger,
        );
        if !challenger.finish() {
            return Err(VerifyError::MalformedProof);
        }
        if !valid {
            return Err(VerifyError::VerificationFailed);
        }
        Ok(())
    }
}

/// The ring-switch tensor `Σ_x eq(x, z) ⊗ eq(x, q)` ([`eval_rs_eq_prefix`])
/// at an extension point `q`: over GF(2^128) ⊗ GF(2^256) =
/// (GF(2^128) ⊗ GF(2^128)) ⊕ (GF(2^128) ⊗ GF(2^128))·Y, kept as the pair
/// `(T₀, T₁)` of `T₀ + T₁·(1 ⊗ Y)`. Each variable multiplies by
/// `1 + z ⊗ 1 + 1 ⊗ (q₀ + q₁Y)` with `Y² = Y + c`:
/// `T₀ ← T₀ + T₀z + T₀q₀ + T₁·(c·q₁)`, `T₁ ← T₁ + T₁z + T₀q₁ + T₁·(q₀ + q₁)`.
/// The binary residual coordinates and the batching fold act on each
/// coordinate alone, so [`eval_rs_eq_finish_from_prefix_binary_q`] finishes
/// `T₀` and `T₁` separately.
fn eval_rs_eq_prefix_ext(z_vals: &[Gf], query_prefix: &[Gf256]) -> (TensorAlgebra, TensorAlgebra) {
    assert!(query_prefix.len() <= z_vals.len());
    let mut t0 = TensorAlgebra::from_vertical(Gf::ONE);
    let mut t1 = TensorAlgebra::zero();
    for (&z, &q) in z_vals.iter().zip(query_prefix.iter()) {
        let v0 = t0.clone().scale_vertical(z);
        let v1 = t1.clone().scale_vertical(z);
        let h00 = t0.clone().scale_horizontal(q.a);
        let h01 = t0.clone().scale_horizontal(q.b);
        let h1s = t1.clone().scale_horizontal(q.a + q.b);
        let h1c = t1.clone().scale_horizontal(Gf256::C * q.b);
        t0 += &v0;
        t0 += &h00;
        t0 += &h1c;
        t1 += &v1;
        t1 += &h01;
        t1 += &h1s;
    }
    (t0, t1)
}

/// Their 40-byte frame: `m`, `log_inv_rate`, `log_batch_size`, the profile
/// tag (`Fast` = 0) and the hash tag (`Sha256` = 0, `Blake3` = 1), each u64.
impl Encoding<[u8]> for Pcs {
    fn encode(&self) -> impl AsRef<[u8]> {
        let profile_tag = match self.params.profile {
            LigeritoProfile::Fast => 0,
            LigeritoProfile::Slim => 1,
            LigeritoProfile::Secure => 2,
            // Not a profile their enum has; never selected here.
            _ => u64::MAX,
        };
        let hash_tag = match self.params.merkle_hash {
            HashKind::Sha256 => 0,
            HashKind::Blake3 => 1,
        };
        let tags = [
            self.params.m as u64,
            self.params.log_inv_rate as u64,
            self.params.log_batch_size as u64,
            profile_tag,
            hash_tag,
        ];
        let mut encoded = [0u8; 5 * size_of::<u64>()];
        for (chunk, tag) in encoded.chunks_exact_mut(size_of::<u64>()).zip(tags) {
            chunk.copy_from_slice(&tag.to_le_bytes());
        }
        encoded
    }
}

/// The security ladder for `(m, profile)` with the commitment's Merkle hash
/// stamped over the TOML's own — their `pcs::ligerito::security_config`
/// on the `bitz-k4` branch, reading the same `fast` TOMLs this crate embeds.
fn security_config(
    m: usize,
    profile: LigeritoProfile,
    merkle_hash: HashKind,
) -> Result<LigeritoSecurityConfig, ConfigError> {
    let toml = embedded_security_config(m, profile)
        .ok_or(ConfigError::Invalid("no security config for this size and profile"))?;
    let mut security = LigeritoSecurityConfig::from_toml_str(toml)
        .map_err(|_| ConfigError::Invalid("security config"))?;
    security.hash = match merkle_hash {
        HashKind::Sha256 => "sha256",
        HashKind::Blake3 => "blake3",
    }
    .to_owned();
    security
        .validate()
        .map_err(|_| ConfigError::Invalid("security config"))?;
    Ok(security)
}

fn validate_pcs_verifier_prover(
    params: &PcsParams,
    prover: &ProverConfig,
    verifier: &VerifierConfig,
) -> Result<(), ConfigError> {
    let shared_fields_match = prover.log_inv_rates == verifier.log_inv_rates
        && prover.recursive_steps == verifier.recursive_steps
        && prover.initial_log_msg_cols == verifier.initial_log_msg_cols
        && prover.initial_log_num_interleaved == verifier.initial_log_num_interleaved
        && prover.initial_k == verifier.initial_k
        && prover.recursive_log_msg_cols == verifier.recursive_log_msg_cols
        && prover.recursive_ks == verifier.recursive_ks
        && prover.queries == verifier.queries
        && prover.grinding_bits == verifier.grinding_bits
        && prover.fold_grinding_bits == verifier.fold_grinding_bits
        && prover.ood_samples == verifier.ood_samples
        && prover.deep_points == verifier.deep_points
        && prover.projected_rs == verifier.projected_rs
        && prover.merkle_hash == verifier.merkle_hash;
    if !shared_fields_match {
        return Err(ConfigError::Invalid("prover and verifier differ"));
    }
    if verifier.log_inv_rates.first().copied() != Some(params.log_inv_rate) {
        return Err(ConfigError::Invalid("log_inv_rate mismatch"));
    }
    if verifier.merkle_hash != params.merkle_hash {
        return Err(ConfigError::Invalid("merkle_hash mismatch"));
    }
    Ok(())
}

fn checked_pow2(log: usize) -> Option<usize> {
    u32::try_from(log)
        .ok()
        .and_then(|shift| 1usize.checked_shl(shift))
}

fn valid_query_shape(log_columns: usize, log_rate: usize, queries: usize) -> bool {
    queries > 0
        && log_columns
            .checked_add(log_rate)
            .and_then(checked_pow2)
            .is_some_and(|block_len| queries <= block_len)
}

/// Their `validate_verifier_config`; returns `final_log_n`.
fn validate_verifier_config(
    config: &VerifierConfig,
    log_n: usize,
    expected_initial_k: usize,
    beep: bool,
) -> Result<usize, ConfigError> {
    let r = config.recursive_steps;
    let level_count = r
        .checked_add(1)
        .ok_or(ConfigError::Invalid("recursive_steps overflow"))?;
    if r == 0 {
        return Err(ConfigError::Invalid("recursive_steps is zero"));
    }
    if config.recursive_ks.len() != r {
        return Err(ConfigError::Invalid("recursive_ks length"));
    }
    if config.recursive_log_msg_cols.len() != r {
        return Err(ConfigError::Invalid("recursive_log_msg_cols length"));
    }
    if config.log_inv_rates.len() != level_count {
        return Err(ConfigError::Invalid("log_inv_rates length"));
    }
    if config.queries.len() != level_count {
        return Err(ConfigError::Invalid("queries length"));
    }
    if config.grinding_bits.len() != level_count {
        return Err(ConfigError::Invalid("grinding_bits length"));
    }
    if config.fold_grinding_bits.len() != level_count {
        return Err(ConfigError::Invalid("fold_grinding_bits length"));
    }
    if config.ood_samples.len() != level_count {
        return Err(ConfigError::Invalid("ood_samples length"));
    }
    if config.initial_k != expected_initial_k {
        return Err(ConfigError::Invalid("initial_k mismatch"));
    }
    if config.initial_log_num_interleaved != config.initial_k {
        return Err(ConfigError::Invalid("initial_log_num_interleaved mismatch"));
    }
    // Flock's opener binds level 0 by the opened claim itself (no OOD
    // sample there); a BEEP opener draws DEEP points at every level, and its
    // folds use them as `deep_points` says.
    if beep {
        if config.ood_samples.contains(&0) {
            return Err(ConfigError::Invalid("a BEEP level without DEEP points"));
        }
        if beep::verifier_fold_points(config).is_none() {
            return Err(ConfigError::Invalid(
                "deep_points is not a schedule of DEEP points",
            ));
        }
    } else if config.ood_samples[0] != 0 {
        return Err(ConfigError::Invalid("ood_samples[0] is nonzero"));
    } else if !config.deep_points.is_empty() {
        return Err(ConfigError::Invalid("deep_points outside a BEEP ladder"));
    }
    if config.projected_rs {
        let cols = std::iter::once(config.initial_log_msg_cols)
            .chain(config.recursive_log_msg_cols.iter().copied());
        if !beep
            || cols
                .zip(&config.log_inv_rates)
                .any(|(d, &r)| flock_core::pcs::ligerito::prs::radius(d, r).is_none())
        {
            return Err(ConfigError::Invalid("invalid projected RS ladder"));
        }
    }
    if config.log_inv_rates.contains(&0) {
        return Err(ConfigError::Invalid("log_inv_rates contains zero"));
    }
    if config
        .grinding_bits
        .iter()
        .any(|&bits| u32::try_from(bits).is_err())
    {
        return Err(ConfigError::Invalid("grinding_bits exceeds u32"));
    }
    if config
        .fold_grinding_bits
        .iter()
        .any(|&bits| u32::try_from(bits).is_err())
    {
        return Err(ConfigError::Invalid("fold_grinding_bits exceeds u32"));
    }
    let mut remaining = log_n
        .checked_sub(config.initial_k)
        .ok_or(ConfigError::Invalid("initial_k exceeds log_n"))?;
    if config.initial_log_msg_cols != remaining {
        return Err(ConfigError::Invalid("initial_log_msg_cols mismatch"));
    }
    if checked_pow2(config.initial_k).is_none() {
        return Err(ConfigError::Invalid("initial_k exceeds platform width"));
    }
    if !valid_query_shape(remaining, config.log_inv_rates[0], config.queries[0]) {
        return Err(ConfigError::Invalid("queries[0]"));
    }
    for level in 0..r {
        let k = config.recursive_ks[level];
        if k == 0 {
            return Err(ConfigError::Invalid("recursive_ks contains zero"));
        }
        if checked_pow2(k).is_none() {
            return Err(ConfigError::Invalid("recursive_ks exceeds platform width"));
        }
        remaining = remaining
            .checked_sub(k)
            .ok_or(ConfigError::Invalid("recursive_ks exceed log_n"))?;
        if config.recursive_log_msg_cols[level] != remaining {
            return Err(ConfigError::Invalid("recursive_log_msg_cols mismatch"));
        }
        if !valid_query_shape(
            remaining,
            config.log_inv_rates[level + 1],
            config.queries[level + 1],
        ) {
            return Err(ConfigError::Invalid("queries"));
        }
    }
    if remaining > 32 {
        return Err(ConfigError::Invalid("final_log_n exceeds 32"));
    }
    if checked_pow2(remaining).is_none() {
        return Err(ConfigError::Invalid("final_log_n exceeds platform width"));
    }
    Ok(remaining)
}

fn validate_prover_data(pcs: &Pcs, hint: &FlockCommitHint) -> Result<(), ProveError> {
    let expected = &pcs.params;
    let actual = &hint.commitment.params;
    if pcs.prover_config.projected_rs != hint.projected_rs
        || expected.m != actual.m
        || expected.log_inv_rate != actual.log_inv_rate
        || expected.log_batch_size != actual.log_batch_size
        || expected.profile != actual.profile
        || expected.merkle_hash != actual.merkle_hash
    {
        return Err(ProveError::ProverDataMismatch);
    }
    Ok(())
}

fn validate_inner_product_claim(pcs: &Pcs, claim: &LinearClaimGf) -> Result<(), QueryError> {
    if claim
        .row_weights()
        .len()
        .checked_mul(claim.column_weights().len())
        != Some(pcs.bit_len)
    {
        return Err(QueryError::WeightLengthMismatch);
    }
    Ok(())
}

fn validate_sum_claim(pcs: &Pcs, claim: &SumClaimGf) -> Result<(), QueryError> {
    if claim.rows().checked_mul(claim.columns()) != Some(pcs.bit_len) {
        return Err(QueryError::WeightLengthMismatch);
    }
    Ok(())
}

/// Query validation shared by prover and verifier entry points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueryError {
    WeightLengthMismatch,
    PointLengthMismatch,
    Internal,
}

impl From<QueryError> for ProveError {
    fn from(error: QueryError) -> Self {
        match error {
            QueryError::WeightLengthMismatch => Self::WeightLengthMismatch,
            QueryError::PointLengthMismatch => Self::PointLengthMismatch,
            QueryError::Internal => Self::Internal,
        }
    }
}

impl From<QueryError> for VerifyError {
    fn from(error: QueryError) -> Self {
        match error {
            QueryError::WeightLengthMismatch => Self::WeightLengthMismatch,
            QueryError::PointLengthMismatch => Self::PointLengthMismatch,
            QueryError::Internal => Self::Internal,
        }
    }
}

// ---------------------------------------------------------------------
// Statement frames and the ring switch
// ---------------------------------------------------------------------

fn bind_mle_statement(
    pcs: &Pcs,
    root: &[u8; 32],
    point: &[Gf],
    target: Gf,
    transcript: &mut impl PublicTranscript,
) {
    transcript.public_message(MLE_STATEMENT_LABEL);
    transcript.public_message(root);
    transcript.public_message(pcs);
    transcript.public_message(&(point.len() as u64));
    for coordinate in point {
        transcript.public_message(coordinate);
    }
    transcript.public_message(&target);
}

fn bind_inner_product_statement(
    pcs: &Pcs,
    root: &[u8; 32],
    claim: &LinearClaimGf,
    transcript: &mut impl PublicTranscript,
) {
    transcript.public_message(INNER_PRODUCT_STATEMENT_LABEL);
    transcript.public_message(root);
    transcript.public_message(pcs);
    claim.absorb_into(transcript);
}

fn bind_sum_statement(
    pcs: &Pcs,
    root: &[u8; 32],
    claim: &SumClaimGf,
    transcript: &mut impl PublicTranscript,
) {
    transcript.public_message(INNER_PRODUCT_SUM_STATEMENT_LABEL);
    transcript.public_message(root);
    transcript.public_message(pcs);
    transcript.public_message(claim);
}

/// Binds the caller's Round-0 claim (the point, the value) and draws its
/// batching scalar `η_ood`.
fn bind_ood_claim(transcript: &mut impl PublicTranscript, point: &[Gf], y: Gf) {
    transcript.public_message(OOD_CLAIM_LABEL);
    transcript.public_message(&(point.len() as u64));
    for coordinate in point {
        transcript.public_message(coordinate);
    }
    transcript.public_message(&y);
}

/// Binds a BEEP ladder's Round-0 claim: a BLAKE3 digest of level 0's DEEP
/// points (their count, each one's arity and coordinates) and of the
/// answers to the first of them, as one message (a claim of ten points is
/// two hundred field elements). No scalar follows: the claim is not batched
/// (see [`Pcs::prove_mle`]).
fn bind_deep_claim(transcript: &mut impl PublicTranscript, claim: &DeepRoundClaim) {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEEP_CLAIM_LABEL);
    hasher.update(&(claim.points.len() as u64).to_le_bytes());
    hasher.update(&(claim.answers.len() as u64).to_le_bytes());
    for point in &claim.points {
        hasher.update(&(point.len() as u64).to_le_bytes());
        for coordinate in point {
            hasher.update(&coordinate.to_bytes());
        }
    }
    for answer in &claim.answers {
        hasher.update(&answer.to_bytes());
    }
    transcript.public_message(DEEP_CLAIM_LABEL);
    transcript.public_message(hasher.finalize().as_bytes());
}

/// [`bind_ood_claim`] for a GF(2^256) claim: each value as its two
/// coordinates, `a` then `b`.
fn bind_ood_claim_ext(transcript: &mut impl PublicTranscript, point: &[Gf256], y: Gf256) {
    transcript.public_message(OOD_CLAIM_EXT_LABEL);
    transcript.public_message(&(point.len() as u64));
    for coordinate in point {
        transcript.public_message(&coordinate.a);
        transcript.public_message(&coordinate.b);
    }
    transcript.public_message(&y.a);
    transcript.public_message(&y.b);
}



fn batch_claims(claims: &[Gf; CLAIM_COUNT], batching_weights: &[Gf]) -> Gf {
    debug_assert_eq!(batching_weights.len(), CLAIM_COUNT);
    let transposed_claims = tensor_algebra_transpose(claims);
    inner_product(&transposed_claims, batching_weights)
}

/// The fewest suffix variables [`SuffixEq::new`] splits: flock's split fold
/// of the claims walks whole 16-element chunks of the low factor
/// (`split_n_lo` is at least 4). A BitZ opener's suffix has `m − 7`
/// variables, at least 13 under the crate's Ligerito selections, which
/// resolve for `m = 20..35` only; the logarithmic scheme's explicit ladders
/// open smaller commitments, and [`Pcs::prove_mle`] keeps the table of a
/// shorter suffix whole.
const SPLIT_MIN_VARS: usize = 4;

/// `eq(·, point[7..])` over the packed positions, which the ring-switch
/// claims and the Ligerito basis are folded against, as two factors: entry
/// `j·|lo| + i` of the table is `lo[i]·hi[j]`.
///
/// The factors (flock's `build_eq_split` at `split_n_lo`, `2^10` and `2^11`
/// entries for `2^28` committed bits, or at the committed grid's row/column
/// boundary when the claims come from its columns) replace a
/// `2^{m−7}`-entry table: no `2^{m−6}` multiplications to build it and no
/// pass over it per consumer. The claims come from the packed columns
/// ([`claims_from_columns`]) or from flock's split fold, which sums a block
/// against `lo` and scales the block's 128 sums by its `hi` entry; the
/// basis from flock's fused split fold, which forms each table entry with
/// one multiplication, adds the out-of-domain term if there is one,
/// accumulates Ligerito's first message when a block holds whole pairs,
/// and writes into a buffer of flock's scratch pool, where Ligerito
/// returns it after its first fold.
/// Each gives the field elements of the fold against the full table: the
/// table entry is that product, exactly, and the sums are the same sums
/// regrouped.
struct SuffixEq {
    lo: Vec<Gf>,
    hi: Vec<Gf>,
}

impl SuffixEq {
    /// The table split for flock's folds.
    fn new(suffix_point: &[Gf]) -> Self {
        assert!(
            suffix_point.len() >= SPLIT_MIN_VARS,
            "the ring-switch suffix has {} variables; its split eq table needs at least {}",
            suffix_point.len(),
            SPLIT_MIN_VARS
        );
        let (lo, hi) = build_eq_split(suffix_point, split_n_lo(suffix_point.len()));
        Self { lo, hi }
    }

    /// The number of table entries, `2^{m−7}`.
    fn len(&self) -> usize {
        self.lo.len() * self.hi.len()
    }
}

/// The fewest column variables of the committed grid from which the
/// ring-switch claims are read off its packed columns
/// ([`claims_from_columns`]) rather than folded out of the packed message.
/// On a grid of `2^t` rows by `2^s` columns the column pass writes a
/// combination of `2^t` elements, `2^(7 - s)` times the packed message the
/// fold reads, so the route gains with the columns. Measured on an Apple
/// M5 Pro (6 performance + 12 slower cores), the claims alone on grids of
/// 2^24 and 2^26 bits at 1, 6 and 18 threads and of 2^28 bits on all
/// cores: from 2^8 columns the column route was the faster everywhere
/// (2^24 bits: 0.51 against 0.99 ms at one thread, 0.15 against 0.20 at
/// six; 2^28 bits: 1.19 against 1.41); at 2^7 columns it lost on all cores
/// at 2^28 bits (1.48 against 1.39), at 2^6 with more than one thread, at
/// 2^5 everywhere. The reference shape has 2^8 columns or more from n = 18.
/// A wrong value costs speed only.
const CLAIMS_FROM_COLUMNS_MIN_COL_VARS: usize = 8;

/// The 128 ring-switch claims `s_v[u] = Σ_j eq(j, suffix)·bit_u(P[j])` from
/// the committed grid's packed columns, `2^t` rows by `2^s` columns.
///
/// Element `c·2^{t−7} + i` of the packed message `P` holds rows
/// `128i..128i+127` of column `c`, and the suffix point is the row
/// coordinates above the seventh followed by the column coordinates, so
/// with `eq_rows`, `eq_cols` the eq tables of those two parts the weight of
/// that element is `eq_rows[i]·eq_cols[c]` and
///
/// `s_v[u] = Σ_i eq_rows[i]·C[128i + u]`, `C[b] = Σ_c eq_cols[c]·bit(c, b)`.
///
/// `C` is the sumcheck's column combination at the column point: one pass
/// of byte-table lookups over the packed columns, eight per 64 bits, where
/// flock's fold of the packed message takes 32 per 128 bits and a bit
/// transpose. The outer sums are `2^t` multiplications, unreduced partial
/// sums per task of [`CLAIM_ROWS_PER_TASK`] weights, added up and reduced
/// once per claim. Each claim is the same sum of the same products as the
/// fold's, regrouped, so the same field element.
fn claims_from_columns(
    layout: &IntegerMatrixLayout,
    columns: &[Vec<u64>],
    eq_rows: &[Gf],
    eq_cols: &[Gf],
    wide: bool,
) -> [Gf; CLAIM_COUNT] {
    #[cfg(feature = "parallel")]
    use rayon::prelude::*;
    wide_if(wide, || {
        let combined = xi_combined_rows_packed(layout, columns, eq_cols);
        debug_assert_eq!(combined.len(), eq_rows.len() * CLAIM_COUNT);
        let partials: Vec<[Gf128Product; CLAIM_COUNT]> =
            crate::cfg_chunks!(combined, CLAIM_COUNT * CLAIM_ROWS_PER_TASK)
                .zip(crate::cfg_chunks!(eq_rows, CLAIM_ROWS_PER_TASK))
                .map(|(blocks, weights)| {
                    let mut sums = [Gf128Product::zero(); CLAIM_COUNT];
                    for (block, &weight) in blocks.chunks_exact(CLAIM_COUNT).zip(weights) {
                        for (sum, &value) in sums.iter_mut().zip(block) {
                            *sum ^= weight.mul_unreduced(value);
                        }
                    }
                    sums
                })
                .collect();
        let mut sums = [Gf128Product::zero(); CLAIM_COUNT];
        for partial in &partials {
            for (sum, &value) in sums.iter_mut().zip(partial) {
                *sum ^= value;
            }
        }
        sums.map(Gf128Product::reduce)
    })
}

/// Weights per task of the outer sums of [`claims_from_columns`]: 2^14
/// multiplications, a few microseconds, and a 4 KB partial per task. Not
/// swept; a wrong value costs speed only.
const CLAIM_ROWS_PER_TASK: usize = 128;

/// A validated MLE point for ring switching.
struct RingSwitch<'a> {
    point: &'a [Gf],
}

impl<'a> RingSwitch<'a> {
    fn new(point: &'a [Gf], variable_count: usize) -> Result<Self, QueryError> {
        if point.len() != variable_count {
            return Err(QueryError::PointLengthMismatch);
        }
        if variable_count < LOG_PACKING {
            return Err(QueryError::Internal);
        }
        Ok(Self { point })
    }

    fn suffix_dimension(&self) -> usize {
        self.point.len() - LOG_PACKING
    }
}

// ---------------------------------------------------------------------
// The Ligerito proof as a hint
// ---------------------------------------------------------------------

/// What a verifier keeps from one opening's ring switch for the residual
/// basis evaluation (the closure [`Pcs::verify_mle`] builds inline).
struct RingState {
    suffix_point: Vec<Gf>,
    batching_weights: Vec<Gf>,
    packed_target: Gf,
    ood: Option<(Vec<Gf>, Gf)>,
}

impl RingState {
    /// The packed basis at `ris ++ y` for every residual `y`.
    fn evaluate(&self, ris: &[Gf], yr_log_n: usize) -> Vec<Gf> {
        let suffix_point = &self.suffix_point;
        if yr_log_n > 32 || ris.len().checked_add(yr_log_n) != Some(suffix_point.len()) {
            return Vec::new();
        }
        let Some(yr_len) = 1usize.checked_shl(yr_log_n as u32) else {
            return Vec::new();
        };
        let prefix = eval_rs_eq_prefix(suffix_point, ris);
        let suffix = &suffix_point[ris.len()..];
        let mut out: Vec<Gf> = (0..yr_len)
            .map(|y| {
                eval_rs_eq_finish_from_prefix_binary_q(&prefix, suffix, y as u32, &self.batching_weights)
            })
            .collect();
        if let Some((point, eta)) = &self.ood {
            for (slot, term) in out.iter_mut().zip(ood_residual_evals(ris, yr_log_n, point, *eta)) {
                *slot = *slot + term;
            }
        }
        out
    }
}

impl MergePlan {
    /// A digest of everything the merged run executes: the chain's per-level
    /// parameters, the branch's level 0, where it joins and the residual.
    pub fn digest(&self) -> [u8; 32] {
        let vc = &self.verifier_config;
        let mut h = blake3::Hasher::new();
        h.update(b"bitz/merge-plan/v1");
        let mut put = |label: &[u8], values: &[usize]| {
            h.update(label);
            h.update(&(values.len() as u64).to_le_bytes());
            for &v in values {
                h.update(&(v as u64).to_le_bytes());
            }
        };
        put(b"rates", &vc.log_inv_rates);
        put(b"ks", &vc.recursive_ks);
        put(b"msg-cols", &vc.recursive_log_msg_cols);
        put(b"queries", &vc.queries);
        put(b"grinding", &vc.grinding_bits);
        put(b"fold-grinding", &vc.fold_grinding_bits);
        put(b"ood", &vc.ood_samples);
        for points in &vc.deep_points {
            put(b"deep-points", points);
        }
        put(
            b"shape",
            &[vc.initial_k, vc.initial_log_msg_cols, vc.recursive_steps, self.merge_iter, self.final_log_n],
        );
        let b = &self.branch;
        put(b"branch", &[b.log_inv_rate, b.initial_k, b.queries, b.grinding_bits, b.fold_grinding_bits]);
        *h.finalize().as_bytes()
    }
}

/// How a second commitment joins the first one's Ligerito run (see
/// [`Pcs::prove_lin_pair`]): the merged chain's configurations, the
/// branch's level-0 parameters, the recursion iteration after which it
/// joins, and the merged chain's residual size.
#[derive(Clone, Debug)]
pub struct MergePlan {
    pub prover_config: ProverConfig,
    pub verifier_config: VerifierConfig,
    pub branch: BranchLevel0,
    pub merge_iter: usize,
    pub final_log_n: usize,
}

/// Bytes [`Pcs::prove_lin_pair`] wrote, as (narg, hints): each claim's
/// reduction, the merged Ligerito run, the second tree's level-0 opening.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairSizes {
    pub reduce_a: (usize, usize),
    pub reduce_b: (usize, usize),
    pub chain: (usize, usize),
    pub branch: (usize, usize),
}

fn write_branch_proof(proof: &RecursiveProof, transcript: &mut ProverState) -> Result<(), ProveError> {
    let bytes = proof_options().serialize(proof).map_err(|_| ProveError::SerializationFailed)?;
    transcript.hint_bytes(&bytes);
    Ok(())
}

fn read_branch_proof(transcript: &mut VerifierState<'_>) -> Result<RecursiveProof, VerifyError> {
    let bytes = transcript
        .hint_bytes(PROOF_HINT_LIMIT)
        .map_err(|_| VerifyError::MalformedProof)?;
    proof_options()
        .deserialize(&bytes)
        .map_err(|_| VerifyError::MalformedProof)
}

fn proof_options() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(PROOF_HINT_LIMIT as u64)
        .reject_trailing_bytes()
}

fn write_opening_proof(proof: &LigeritoProof, transcript: &mut ProverState) -> Result<(), ProveError> {
    let proof_bytes = proof_options().serialize(proof).map_err(|error| {
        if matches!(error.as_ref(), bincode::ErrorKind::SizeLimit) {
            ProveError::ProofTooLarge
        } else {
            ProveError::SerializationFailed
        }
    })?;
    transcript.hint_bytes(&proof_bytes);
    Ok(())
}

fn write_opening_proof_ext(proof: &LigeritoProofExt, transcript: &mut ProverState) -> Result<(), ProveError> {
    let proof_bytes = proof_options().serialize(proof).map_err(|error| {
        if matches!(error.as_ref(), bincode::ErrorKind::SizeLimit) {
            ProveError::ProofTooLarge
        } else {
            ProveError::SerializationFailed
        }
    })?;
    transcript.hint_bytes(&proof_bytes);
    Ok(())
}

fn read_opening_proof_ext(transcript: &mut VerifierState<'_>) -> Result<LigeritoProofExt, VerifyError> {
    let proof_bytes = transcript
        .hint_bytes(PROOF_HINT_LIMIT)
        .map_err(|_| VerifyError::MalformedProof)?;
    proof_options()
        .deserialize(&proof_bytes)
        .map_err(|_| VerifyError::MalformedProof)
}

fn read_opening_proof(transcript: &mut VerifierState<'_>) -> Result<LigeritoProof, VerifyError> {
    let proof_bytes = transcript
        .hint_slice(PROOF_HINT_LIMIT)
        .map_err(|_| VerifyError::MalformedProof)?;
    decode_opening_proof(proof_bytes)
}

/// The proof from the bytes `write_opening_proof` makes of it. A Merkle hash
/// is 32 bytes on the wire, and the derived decoder of `[u8; 32]` reads them
/// one at a time, each read with its own limit and end-of-input check: most
/// of the decoding, for the few thousand hashes of a proof. With fixed-width
/// integers the same 32 bytes are four little-endian words, so the `Wire*`
/// types below repeat the proof field for field with its hashes read that
/// way. The same byte strings decode, to the same proof.
fn decode_opening_proof(bytes: &[u8]) -> Result<LigeritoProof, VerifyError> {
    proof_options()
        .deserialize::<WireProof>(bytes)
        .map(LigeritoProof::from)
        .map_err(|_| VerifyError::MalformedProof)
}

struct WireHash(Hash);

impl<'de> serde::Deserialize<'de> for WireHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let words = <[u64; 4] as serde::Deserialize>::deserialize(deserializer)?;
        let mut hash = [0u8; 32];
        for (bytes, word) in hash.chunks_exact_mut(8).zip(words) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        Ok(Self(hash))
    }
}

fn hashes(wire: Vec<WireHash>) -> Vec<Hash> {
    wire.into_iter().map(|hash| hash.0).collect()
}

#[derive(serde::Deserialize)]
struct WireLevel {
    opened_rows: Vec<Vec<Gf>>,
    merkle_proof: Vec<WireHash>,
}

impl From<WireLevel> for RecursiveProof {
    fn from(wire: WireLevel) -> Self {
        Self {
            opened_rows: wire.opened_rows,
            merkle_proof: hashes(wire.merkle_proof),
        }
    }
}

#[derive(serde::Deserialize)]
struct WireFinal {
    yr: Vec<Gf>,
    opened_rows: Vec<Vec<Gf>>,
    merkle_proof: Vec<WireHash>,
}

/// `LigeritoProof`, in its field order and with its defaults.
#[derive(serde::Deserialize)]
struct WireProof {
    initial_root: WireHash,
    initial_proof: WireLevel,
    recursive_roots: Vec<WireHash>,
    recursive_proofs: Vec<WireLevel>,
    final_proof: WireFinal,
    sumcheck_transcript: Vec<SumcheckMessage>,
    #[serde(default)]
    grinding_nonces: Vec<u64>,
    #[serde(default)]
    ood_values: Vec<Gf>,
    #[serde(default)]
    fold_grinding_nonces: Vec<u64>,
}

impl From<WireProof> for LigeritoProof {
    fn from(wire: WireProof) -> Self {
        Self {
            initial_root: wire.initial_root.0,
            initial_proof: wire.initial_proof.into(),
            recursive_roots: hashes(wire.recursive_roots),
            recursive_proofs: wire.recursive_proofs.into_iter().map(RecursiveProof::from).collect(),
            final_proof: FinalProof {
                yr: wire.final_proof.yr,
                opened_rows: wire.final_proof.opened_rows,
                merkle_proof: hashes(wire.final_proof.merkle_proof),
            },
            sumcheck_transcript: wire.sumcheck_transcript,
            grinding_nonces: wire.grinding_nonces,
            ood_values: wire.ood_values,
            fold_grinding_nonces: wire.fold_grinding_nonces,
        }
    }
}

/// Bytes of each part of the Ligerito proof in an opening's hint stream (its
/// last length-prefixed string), in the proof's own encoding: per level the
/// opened rows and the Merkle multiproof, then the final message, roots,
/// sumcheck messages, nonces and OOD values (diagnostic only). The parts
/// sum to the hint stream's length.
pub fn ligerito_hint_parts(hints: &[u8], extension: bool) -> Option<Vec<(String, usize)>> {
    fn size<T: serde::Serialize + ?Sized>(value: &T) -> usize {
        proof_options()
            .serialized_size(value)
            .map_or(0, |bytes| bytes as usize)
    }
    fn level<T: serde::Serialize>(name: &str, rows: &[Vec<T>], merkle: &[[u8; 32]]) -> [(String, usize); 2] {
        let width = rows.first().map_or(0, Vec::len);
        [
            (format!("{name} rows ({} x {width})", rows.len()), size(rows)),
            (format!("{name} merkle ({} hashes)", merkle.len()), size(merkle)),
        ]
    }
    let mut rest = hints;
    let mut last = None;
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len) as usize;
        if tail.len() < len {
            return None;
        }
        last = Some(&tail[..len]);
        rest = &tail[len..];
    }
    let blob = last?;
    macro_rules! parts_of {
        ($proof:expr) => {{
            let proof = $proof;
            let mut parts = vec![("root".to_string(), size(&proof.initial_root))];
            let initial = &proof.initial_proof;
            parts.extend(level("L0", &initial.opened_rows, &initial.merkle_proof));
            for (i, p) in proof.recursive_proofs.iter().enumerate() {
                parts.extend(level(&format!("L{}", i + 1), &p.opened_rows, &p.merkle_proof));
            }
            let last_level = format!("L{} (final)", proof.recursive_proofs.len() + 1);
            let fin = &proof.final_proof;
            parts.extend(level(&last_level, &fin.opened_rows, &fin.merkle_proof));
            parts.push((format!("final message ({} values)", fin.yr.len()), size(&fin.yr)));
            parts.push((
                format!("recursive roots ({})", proof.recursive_roots.len()),
                size(&proof.recursive_roots),
            ));
            parts.push((
                format!("sumcheck ({} messages)", proof.sumcheck_transcript.len()),
                size(&proof.sumcheck_transcript),
            ));
            parts.push((
                "nonces".to_string(),
                size(&proof.grinding_nonces) + size(&proof.fold_grinding_nonces),
            ));
            parts.push((format!("OOD values ({})", proof.ood_values.len()), size(&proof.ood_values)));
            // The hint string's length and the recursive levels' vector length.
            let levels: usize = proof
                .recursive_proofs
                .iter()
                .map(|p| size(&p.opened_rows) + size(&p.merkle_proof))
                .sum();
            parts.push((
                "hint framing".to_string(),
                hints.len() - blob.len() + size(&proof.recursive_proofs) - levels,
            ));
            parts
        }};
    }
    let parts = if extension {
        parts_of!(proof_options().deserialize::<LigeritoProofExt>(blob).ok()?)
    } else {
        parts_of!(proof_options().deserialize::<LigeritoProof>(blob).ok()?)
    };
    Some(parts)
}

fn rows_match<T>(rows: &[Vec<T>], expected_rows: usize, expected_width: usize) -> bool {
    rows.len() == expected_rows && rows.iter().all(|row| row.len() == expected_width)
}

fn positive_fold_nonce_count(config: &VerifierConfig) -> Result<usize, VerifyError> {
    let initial = config.initial_k.min(config.fold_grinding_bits[0]);
    config
        .recursive_ks
        .iter()
        .zip(config.fold_grinding_bits.iter().skip(1))
        .try_fold(initial, |sum, (&k, &bits)| sum.checked_add(k.min(bits)))
        .ok_or(VerifyError::Internal)
}

/// Their `validate_ligerito_proof_shape`: every prover-supplied dimension
/// against the config, before the replay.
/// The shape checks of [`validate_ligerito_proof_shape`], shared by the
/// base and extension proofs (their fields have the same names).
macro_rules! check_ligerito_proof_shape {
    ($lig:ident, $config:ident, $final_log_n:ident, $expected_root:ident) => {{
        let (lig, config, final_log_n, expected_root) = ($lig, $config, $final_log_n, $expected_root);

    if &lig.initial_root != expected_root {
        return Err(VerifyError::VerificationFailed);
    }
    let r = config.recursive_steps;
    if lig.recursive_roots.len() != r
        || lig.recursive_proofs.len() != r - 1
        || lig.grinding_nonces.len() != r + 1
    {
        return Err(VerifyError::VerificationFailed);
    }
    let expected_ood = config
        .ood_samples
        .iter()
        .skip(1)
        .try_fold(0usize, |sum, &count| sum.checked_add(count))
        .ok_or(VerifyError::Internal)?;
    let expected_fold_nonces = positive_fold_nonce_count(config)?;
    let initial_sumchecks = 1usize
        .checked_add(config.initial_k)
        .ok_or(VerifyError::Internal)?;
    let expected_sumchecks = config
        .recursive_ks
        .iter()
        .try_fold(initial_sumchecks, |sum, &k| sum.checked_add(k))
        .and_then(|sum| sum.checked_add(r))
        .and_then(|sum| sum.checked_add(expected_ood))
        .ok_or(VerifyError::Internal)?;
    if lig.ood_values.len() != expected_ood
        || lig.fold_grinding_nonces.len() != expected_fold_nonces
        || lig.sumcheck_transcript.len() != expected_sumchecks
    {
        return Err(VerifyError::VerificationFailed);
    }
    let initial_width = checked_pow2(config.initial_k).ok_or(VerifyError::Internal)?;
    if !rows_match(&lig.initial_proof.opened_rows, config.queries[0], initial_width) {
        return Err(VerifyError::VerificationFailed);
    }
    for (level, recursive) in lig.recursive_proofs.iter().enumerate() {
        let width = checked_pow2(config.recursive_ks[level]).ok_or(VerifyError::Internal)?;
        if !rows_match(&recursive.opened_rows, config.queries[level + 1], width) {
            return Err(VerifyError::VerificationFailed);
        }
    }
    let last_k = *config.recursive_ks.last().ok_or(VerifyError::Internal)?;
    let final_width = checked_pow2(last_k).ok_or(VerifyError::Internal)?;
    let final_yr_len = checked_pow2(final_log_n).ok_or(VerifyError::Internal)?;
    if !rows_match(&lig.final_proof.opened_rows, config.queries[r], final_width)
        || lig.final_proof.yr.len() != final_yr_len
    {
        return Err(VerifyError::VerificationFailed);
    }
    Ok(())
    }};
}

fn validate_ligerito_proof_shape(
    lig: &LigeritoProof,
    config: &VerifierConfig,
    final_log_n: usize,
    expected_root: &Hash,
) -> Result<(), VerifyError> {
    check_ligerito_proof_shape!(lig, config, final_log_n, expected_root)
}

/// [`validate_ligerito_proof_shape`] for a BEEP proof: no DEEP values (the
/// opening's are in the transcript, where the verifier reads them, and
/// level 0's answers are the Round-0 claim's), one sumcheck message per fold
/// and per introduce, and one fold nonce per fold round of a level that
/// grinds (BEEP's fold grind does not taper).
fn validate_ligerito_proof_shape_beep(
    lig: &LigeritoProof,
    config: &VerifierConfig,
    final_log_n: usize,
    expected_root: &Hash,
) -> Result<(), VerifyError> {
    if &lig.initial_root != expected_root {
        return Err(VerifyError::VerificationFailed);
    }
    let r = config.recursive_steps;
    // The DEEP values are in the transcript, where the verifier reads
    // them: the hint holds none.
    let expected = (
        0,
        beep::fold_nonce_count(config).ok_or(VerifyError::Internal)?,
        beep::sumcheck_message_count(config).ok_or(VerifyError::Internal)?,
    );
    if lig.recursive_roots.len() != r
        || lig.recursive_proofs.len() != r - 1
        || lig.grinding_nonces.len() != r + 1
        || (
            lig.ood_values.len(),
            lig.fold_grinding_nonces.len(),
            lig.sumcheck_transcript.len(),
        ) != expected
    {
        return Err(VerifyError::VerificationFailed);
    }
    let initial_width = checked_pow2(config.initial_k).ok_or(VerifyError::Internal)?;
    if !rows_match(
        &lig.initial_proof.opened_rows,
        config.queries[0],
        initial_width,
    ) {
        return Err(VerifyError::VerificationFailed);
    }
    for (level, recursive) in lig.recursive_proofs.iter().enumerate() {
        let width = checked_pow2(config.recursive_ks[level]).ok_or(VerifyError::Internal)?;
        if !rows_match(&recursive.opened_rows, config.queries[level + 1], width) {
            return Err(VerifyError::VerificationFailed);
        }
    }
    let last_k = *config.recursive_ks.last().ok_or(VerifyError::Internal)?;
    let final_width = checked_pow2(last_k).ok_or(VerifyError::Internal)?;
    let final_yr_len = checked_pow2(final_log_n).ok_or(VerifyError::Internal)?;
    if !rows_match(&lig.final_proof.opened_rows, config.queries[r], final_width)
        || lig.final_proof.yr.len() != final_yr_len
    {
        return Err(VerifyError::VerificationFailed);
    }
    Ok(())
}

/// [`validate_ligerito_proof_shape`] for the GF(2^256) opening's proof.
fn validate_ligerito_proof_shape_ext(
    lig: &LigeritoProofExt,
    config: &VerifierConfig,
    final_log_n: usize,
    expected_root: &Hash,
) -> Result<(), VerifyError> {
    check_ligerito_proof_shape!(lig, config, final_log_n, expected_root)
}

// ---------------------------------------------------------------------
// Flock challenger adapters over the project transcript (their
// `pcs::challenger`)
// ---------------------------------------------------------------------

/// The opening's first observations, checked against what the caller
/// batched: the Ligerito label, then the claimed target — one GF(2^128)
/// value, or a GF(2^256) value's two coordinates (`expected[..count]`).
#[derive(Clone, Copy)]
struct OpeningTargetPrefix {
    label: &'static [u8],
    expected: [Gf; 2],
    count: usize,
    seen: usize,
    label_seen: bool,
}

impl OpeningTargetPrefix {
    fn base(target: Gf) -> Self {
        Self {
            label: LIGERITO_BASIS_LABEL,
            expected: [target, Gf::ZERO],
            count: 1,
            seen: 0,
            label_seen: false,
        }
    }

    fn ext(target: Gf256) -> Self {
        Self {
            label: LIGERITO_BASIS_EXT_LABEL,
            expected: [target.a, target.b],
            count: 2,
            seen: 0,
            label_seen: false,
        }
    }

    /// The BEEP opening's prefix: its own label, then the target.
    fn beep(target: Gf) -> Self {
        Self {
            label: BEEP_LABEL,
            expected: [target, Gf::ZERO],
            count: 1,
            seen: 0,
            label_seen: false,
        }
    }
}

pub(crate) struct ProverChallenger<'a> {
    transcript: &'a mut ProverState,
    failed: bool,
    opening_target: Option<OpeningTargetPrefix>,
}

impl<'a> ProverChallenger<'a> {
    pub(crate) fn new_ligerito(transcript: &'a mut ProverState, expected_target: Gf) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::base(expected_target)),
        }
    }

    /// [`Self::new_ligerito`] for the GF(2^256) opening.
    pub(crate) fn new_ligerito_ext(transcript: &'a mut ProverState, expected_target: Gf256) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::ext(expected_target)),
        }
    }

    /// [`Self::new_ligerito`] for the BEEP opening.
    pub(crate) fn new_ligerito_beep(transcript: &'a mut ProverState, expected_target: Gf) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::beep(expected_target)),
        }
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed || self.opening_target.is_some()
    }
}

pub(crate) struct VerifierChallenger<'a, 'proof> {
    transcript: &'a mut VerifierState<'proof>,
    failed: bool,
    opening_target: Option<OpeningTargetPrefix>,
}

impl<'a, 'proof> VerifierChallenger<'a, 'proof> {
    pub(crate) fn new_ligerito(
        transcript: &'a mut VerifierState<'proof>,
        expected_target: Gf,
    ) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::base(expected_target)),
        }
    }

    /// [`Self::new_ligerito`] for the GF(2^256) opening.
    pub(crate) fn new_ligerito_ext(
        transcript: &'a mut VerifierState<'proof>,
        expected_target: Gf256,
    ) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::ext(expected_target)),
        }
    }

    /// [`Self::new_ligerito`] for the BEEP opening.
    pub(crate) fn new_ligerito_beep(
        transcript: &'a mut VerifierState<'proof>,
        expected_target: Gf,
    ) -> Self {
        Self {
            transcript,
            failed: false,
            opening_target: Some(OpeningTargetPrefix::beep(expected_target)),
        }
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed || self.opening_target.is_some()
    }

    fn read<T>(&mut self) -> Option<T>
    where
        T: Encoding<[u8]> + spongefish::NargDeserialize,
    {
        match self.transcript.prover_message() {
            Ok(value) => Some(value),
            Err(_) => {
                self.failed = true;
                None
            }
        }
    }
}

impl Challenger for ProverChallenger<'_> {
    fn observe_label(&mut self, label: &[u8]) {
        if let Some(prefix) = &mut self.opening_target
            && !prefix.label_seen
        {
            if label != prefix.label {
                self.failed = true;
            }
            prefix.label_seen = true;
        }
        self.transcript.public_message(label);
    }

    fn observe_f128(&mut self, value: Gf) {
        if let Some(mut prefix) = self.opening_target.take() {
            if !prefix.label_seen || value != prefix.expected[prefix.seen] {
                self.failed = true;
            }
            prefix.seen += 1;
            if prefix.seen < prefix.count {
                self.opening_target = Some(prefix);
            }
            self.transcript.public_message(&value);
            return;
        }
        self.transcript.prover_message(&value);
    }

    fn observe_f128_slice(&mut self, values: &[Gf]) {
        self.transcript.prover_message(
            &u32::try_from(values.len()).expect("observed field slice exceeds u32"),
        );
        for &value in values {
            self.observe_f128(value);
        }
    }

    fn observe_bytes(&mut self, bytes: &[u8]) {
        self.transcript.prover_message_bytes(bytes);
    }

    fn sample_f128(&mut self) -> Gf {
        self.transcript.verifier_message::<Gf>()
    }

    fn sample_f128_vec(&mut self, n: usize) -> Vec<Gf> {
        self.transcript.public_message(VECTOR_SQUEEZE_TAG);
        self.transcript.public_message(&(n as u64));
        (0..n).map(|_| self.sample_f128()).collect()
    }

    fn grind_pow(&mut self, bits: u32) -> u64 {
        self.transcript.public_message(POW_TAG);
        self.transcript.public_message(&bits);
        let seed = super::codec::gf_to_bytes(self.transcript.verifier_message::<Gf>());
        let nonce = if bits == 0 {
            find_pow(&seed, bits)
        } else {
            super::clock_grind(super::GRIND_FLOCK, f64::from(bits).exp2(), || find_pow(&seed, bits))
        };
        self.transcript.prover_message(&nonce.to_le_bytes());
        nonce
    }

    fn verify_pow(&mut self, _nonce: u64, _bits: u32) -> bool {
        unreachable!("the prover challenger cannot verify proof of work")
    }
}

impl Challenger for VerifierChallenger<'_, '_> {
    fn observe_label(&mut self, label: &[u8]) {
        if let Some(prefix) = &mut self.opening_target
            && !prefix.label_seen
        {
            if label != prefix.label {
                self.failed = true;
            }
            prefix.label_seen = true;
        }
        self.transcript.public_message(label);
    }

    fn observe_f128(&mut self, value: Gf) {
        if let Some(mut prefix) = self.opening_target.take() {
            if !prefix.label_seen || value != prefix.expected[prefix.seen] {
                self.failed = true;
            }
            prefix.seen += 1;
            if prefix.seen < prefix.count {
                self.opening_target = Some(prefix);
            }
            self.transcript.public_message(&value);
            return;
        }
        if self.read::<Gf>() != Some(value) {
            self.failed = true;
        }
    }

    fn observe_f128_slice(&mut self, values: &[Gf]) {
        let len = u32::try_from(values.len()).expect("observed field slice exceeds u32");
        if self.read::<u32>() != Some(len) {
            self.failed = true;
        }
        for &value in values {
            self.observe_f128(value);
        }
    }

    fn observe_bytes(&mut self, bytes: &[u8]) {
        match self.transcript.prover_message_bytes::<MAX_OBSERVED_BYTES>() {
            Ok(observed) if observed == bytes => {}
            Ok(_) | Err(_) => self.failed = true,
        }
    }

    /// The prover's next field element, from the proof stream: what
    /// [`Self::observe_f128`] would compare a given value with. Not before
    /// the opening's prefix (its label and target) has been observed.
    fn receive_f128(&mut self) -> Option<Gf> {
        if self.opening_target.is_some() {
            self.failed = true;
            return None;
        }
        self.read::<Gf>()
    }

    fn sample_f128(&mut self) -> Gf {
        self.transcript.verifier_message::<Gf>()
    }

    fn sample_f128_vec(&mut self, n: usize) -> Vec<Gf> {
        self.transcript.public_message(VECTOR_SQUEEZE_TAG);
        self.transcript.public_message(&(n as u64));
        (0..n).map(|_| self.sample_f128()).collect()
    }

    fn grind_pow(&mut self, _bits: u32) -> u64 {
        unreachable!("the verifier challenger cannot grind proof of work")
    }

    fn verify_pow(&mut self, nonce: u64, bits: u32) -> bool {
        self.checked_pow(Some(nonce), bits)
    }
}

/// The smallest nonce that passes [`pow_valid`] — exactly what a serial
/// scan from zero returns, found by the crate's multi-lane BLAKE3 scan
/// across the thread pool ([`crate::utils::blake3x4::smallest_pow_nonce`]:
/// the same `blake3(prefix ‖ nonce_le)`, every chunk below the hit's
/// scanned to completion, so the result does not depend on scheduling).
fn find_pow(seed: &[u8; 16], bits: u32) -> u64 {
    if bits == 0 {
        return 0;
    }
    let mut prefix = [0u8; POW_PREFIX.len() + 16];
    prefix[..POW_PREFIX.len()].copy_from_slice(POW_PREFIX);
    prefix[POW_PREFIX.len()..].copy_from_slice(seed);
    #[cfg(feature = "parallel")]
    let found = crate::utils::blake3x4::smallest_pow_nonce(&prefix, bits);
    #[cfg(not(feature = "parallel"))]
    let found = crate::utils::blake3x4::first_pow_nonce(&prefix, 0, u64::MAX, bits);
    let nonce = found.expect("proof-of-work nonce exhausted");
    debug_assert!(pow_valid(seed, nonce, bits));
    nonce
}

/// The proof-of-work domain prefix: their `bitz-pcs-pow-v1` padded by one
/// zero byte, so the 32-byte `prefix ‖ seed` is whole 32-bit words and the
/// crate's scan ([`crate::utils::blake3x4`]) takes its NEON/AVX2 lanes
/// instead of the reference hash (their 31-byte prefix ran every query and
/// fold grind on the scalar path: 2-3 ms per proof at any size, most of
/// the opening below n = 24). Not byte-compatible with worldfnd's PoW.
const POW_PREFIX: &[u8] = b"bitz-pcs-pow-v1\0";

fn pow_valid(seed: &[u8; 16], nonce: u64, bits: u32) -> bool {
    if bits == 0 {
        return nonce == 0;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(POW_PREFIX);
    hasher.update(seed);
    hasher.update(&nonce.to_le_bytes());
    let digest = hasher.finalize();
    leading_zero_bits(digest.as_bytes()) >= bits
}

fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let mut total = 0;
    for byte in bytes {
        let zeros = byte.leading_zeros();
        total += zeros;
        if zeros != 8 {
            break;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ligerito::pack_columns_from_rows;
    use crate::ligerito_flock::add_ood_basis;
    use flock_core::pcs::ring_switch::{
        fold_1b_rows_naive, fold_b128_elems, fold_b128_elems_split,
    };

    /// SplitMix64: the tests' source of bits and field elements.
    fn next_word(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_gf(state: &mut u64) -> Gf {
        Gf {
            lo: next_word(state),
            hi: next_word(state),
        }
    }

    /// The factors of [`SuffixEq`] multiply out to the eq table, and flock's
    /// folds against them are its folds against the table (the ring
    /// switch's claims and basis), for every table size from
    /// `2^SPLIT_MIN_VARS` to `2^9`.
    #[test]
    fn split_suffix_eq_gives_the_folds_of_the_table() {
        let mut state = 0x5EED_0001u64;
        for vars in SPLIT_MIN_VARS..=9usize {
            let point: Vec<Gf> = (0..vars).map(|_| next_gf(&mut state)).collect();
            let table = build_eq(&point);
            let packed: Vec<Gf> = (0..table.len()).map(|_| next_gf(&mut state)).collect();
            let weights: Vec<Gf> = (0..CLAIM_COUNT).map(|_| next_gf(&mut state)).collect();
            let suffix = SuffixEq::new(&point);
            assert_eq!(suffix.len(), table.len());
            let SuffixEq { lo, hi } = &suffix;
            assert_eq!(lo.len() % 16, 0);
            for (j, &entry) in table.iter().enumerate() {
                assert_eq!(
                    lo[j % lo.len()] * hi[j / lo.len()],
                    entry,
                    "vars = {vars}, entry {j}"
                );
            }
            assert_eq!(
                fold_1b_rows_split(&packed, lo, hi, &PaddingSpec::dense(vars + LOG_PACKING)),
                fold_1b_rows_naive(&packed, &table),
                "claims, vars = {vars}"
            );
            assert_eq!(
                fold_b128_elems_split(lo, hi, &weights),
                fold_b128_elems(&table, &weights),
                "basis, vars = {vars}"
            );
        }
    }

    /// A suffix too short for the split table is refused.
    #[test]
    #[should_panic(expected = "split eq table needs at least")]
    fn suffix_eq_refuses_a_short_suffix() {
        SuffixEq::new(&[Gf::zero(); SPLIT_MIN_VARS - 1]);
    }

    /// The claims read off the packed columns are flock's fold of the
    /// packed message against the full suffix table, on random bits and a
    /// random point, for grids on both sides of every chunk size involved.
    #[test]
    fn column_claims_match_the_fold_of_the_packed_message() {
        let mut state = 0x5EED_0002u64;
        for (t, s) in [
            (7, 0), (7, 3), (7, 6), (7, 9), (8, 7), (9, 6), (10, 5), (11, 8), (12, 1), (16, 1),
        ] {
            let layout = IntegerMatrixLayout { row_vars: t, col_vars: s };
            let rows: Vec<Vec<u64>> = (0..layout.cols())
                .map(|_| (0..layout.rows() / 64).map(|_| next_word(&mut state)).collect())
                .collect();
            // The packed message as the commitment lays it out.
            let packed: Vec<Gf> = rows
                .iter()
                .flat_map(|row| row.chunks_exact(2).map(|pair| Gf { lo: pair[0], hi: pair[1] }))
                .collect();
            let columns = pack_columns_from_rows(&layout, &rows);
            let point: Vec<Gf> = (0..t - LOG_PACKING + s).map(|_| next_gf(&mut state)).collect();
            let expected = fold_1b_rows_naive(&packed, &build_eq(&point));
            let (eq_rows, eq_cols) = build_eq_split(&point, t - LOG_PACKING);
            let claims = claims_from_columns(&layout, &columns, &eq_rows, &eq_cols, false);
            assert_eq!(claims.to_vec(), expected, "t = {t}, s = {s}");
        }
    }

    /// One pass with the out-of-domain term and Ligerito's first message
    /// gives the split fold plus [`add_ood_basis`]'s term and the message
    /// formed over the finished basis; for split points on both sides of
    /// [`add_ood_basis`]'s own block size, with and without the term, and a
    /// block of one element (no message).
    #[test]
    fn fused_basis_pass_matches_the_separate_passes() {
        let mut state = 0x5EED_0003u64;
        for (vars, n_lo) in [(3, 0), (1, 1), (4, 1), (5, 4), (9, 4), (9, 5), (13, 4), (14, 13)] {
            let point: Vec<Gf> = (0..vars).map(|_| next_gf(&mut state)).collect();
            let ood_point: Vec<Gf> = (0..vars).map(|_| next_gf(&mut state)).collect();
            let eta = next_gf(&mut state);
            let weights: Vec<Gf> = (0..CLAIM_COUNT).map(|_| next_gf(&mut state)).collect();
            let packed: Vec<Gf> = (0..1usize << vars).map(|_| next_gf(&mut state)).collect();
            let (lo, hi) = build_eq_split(&point, n_lo);
            let (add_lo, add_hi) = ood_basis_factors(&ood_point, n_lo, eta);
            for with_ood in [false, true] {
                let mut expected = fold_b128_elems_split(&lo, &hi, &weights);
                if with_ood {
                    add_ood_basis(&mut expected, &packed, &ood_point, eta, None);
                }
                let add = with_ood.then_some((&add_lo[..], &add_hi[..]));
                let what = format!("vars = {vars}, n_lo = {n_lo}, ood = {with_ood}");
                let (basis, none) = fold_b128_elems_split_fused(&lo, &hi, &weights, add, None);
                assert_eq!(basis, expected, "{what}");
                assert!(none.is_none(), "{what}");
                if lo.len() % 2 == 1 {
                    continue;
                }
                let message = packed.chunks_exact(2).zip(expected.chunks_exact(2)).fold(
                    (Gf::ZERO, Gf::ZERO),
                    |(u0, u2), (f, b)| (u0 + f[0] * b[0], u2 + (f[0] + f[1]) * (b[0] + b[1])),
                );
                let (basis, round0) =
                    fold_b128_elems_split_fused(&lo, &hi, &weights, add, Some(&packed[..]));
                assert_eq!(basis, expected, "{what}");
                assert_eq!(round0, Some(message), "{what}");
            }
        }
    }

    /// The word-wise decoder against the derived one: the same proof from
    /// the prover's bytes, and the same refusal of every cut of them, of a
    /// trailing byte and of lengths that run past the end.
    #[test]
    fn opening_proof_decodes_as_the_derived_decoder_does() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut word = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut element = || Gf::from_polynomial_words([word(), word()]);
        let mut rows = |count: usize, width: usize| -> Vec<Vec<Gf>> {
            (0..count).map(|_| (0..width).map(|_| element()).collect()).collect()
        };
        let initial_rows = rows(3, 4);
        let recursive_rows = [rows(2, 2), rows(0, 0)];
        let final_rows = rows(2, 1);
        let mut element = || Gf::from_polynomial_words([word(), word()]);
        let yr: Vec<Gf> = (0..4).map(|_| element()).collect();
        let sumcheck_transcript: Vec<SumcheckMessage> =
            (0..5).map(|_| SumcheckMessage { u_0: element(), u_2: element() }).collect();
        let ood_values: Vec<Gf> = (0..2).map(|_| element()).collect();
        let mut hash = || -> Hash {
            let mut hash = [0u8; 32];
            for bytes in hash.chunks_exact_mut(8) {
                bytes.copy_from_slice(&word().to_le_bytes());
            }
            hash
        };
        let mut path = |count: usize| -> Vec<Hash> { (0..count).map(|_| hash()).collect() };
        let [first_rows, second_rows] = recursive_rows;
        let proof = LigeritoProof {
            initial_proof: RecursiveProof { opened_rows: initial_rows, merkle_proof: path(7) },
            recursive_roots: path(2),
            recursive_proofs: vec![
                RecursiveProof { opened_rows: first_rows, merkle_proof: path(3) },
                RecursiveProof { opened_rows: second_rows, merkle_proof: path(0) },
            ],
            final_proof: FinalProof { yr, opened_rows: final_rows, merkle_proof: path(1) },
            initial_root: hash(),
            sumcheck_transcript,
            grinding_nonces: vec![word(), 0, word()],
            ood_values,
            fold_grinding_nonces: vec![word()],
        };

        let derived = |bytes: &[u8]| -> Option<LigeritoProof> {
            proof_options().deserialize::<LigeritoProof>(bytes).ok()
        };
        let bytes = proof_options().serialize(&proof).unwrap();
        assert_eq!(derived(&bytes).as_ref(), Some(&proof));
        assert_eq!(decode_opening_proof(&bytes).ok().as_ref(), Some(&proof));

        for cut in 0..bytes.len() {
            assert!(derived(&bytes[..cut]).is_none(), "cut at {cut}");
            assert!(decode_opening_proof(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(derived(&longer).is_none());
        assert!(decode_opening_proof(&longer).is_err());

        // Any change of one byte: a different proof, or a length that no
        // longer fits. Both decoders agree on which, and on the proof.
        for at in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[at] ^= 0x41;
            assert_eq!(decode_opening_proof(&changed).ok(), derived(&changed), "byte {at}");
        }
    }
}
