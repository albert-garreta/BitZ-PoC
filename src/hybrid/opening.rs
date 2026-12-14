//! Round 0 (the out-of-domain sample), one ring switch and one Ligerito
//! continuation, with two-root authentication.
//!
//! The shared opener runs in the Johnson (list-decoding) regime, at rate
//! 1/2 by default (rate 1/8 selectable through the prepared Ligerito
//! selection). The paper's theorem covers that regime only with Round 0: right
//! after the statement, before any other challenge, the prover sends
//! `y = MLE[V](ζ⃗)` of the virtual packed witness `V` at a transcript-drawn
//! `ζ⃗ = (ζ, ζ², ζ⁴, …)`, which pins it to one element of the level-0
//! list before the first forest or PIOP challenge. The claim is `K`-linear
//! in `V`, so it rides the final opening: one extra batching draw `η_ood`
//! adds `η_ood·eq(·, ζ⃗)` to the Ligerito basis and `η_ood·y` to its
//! target, and the verifier folds that term succinctly. Every primitive is
//! the audited one of [`crate::ligerito_flock`] (Round 0 of the paper's
//! core IOP); nothing here re-derives a bound.
use super::{CompositionProfile, Error, Gf};
use crate::{
    ligerito::RingSwitchProof,
    ligerito_flock::{
        OodProverClaim, OodRound, OodRoundParams, OodVerifierClaim, prove_ood_round_packed,
        verify_ood_round,
    },
    piop::spartan::profile::{IopSecurityProfile, MAX_DERIVED_GRINDING_BITS},
    transcript::Blake3Transcript,
};
use flock_core::{
    field::Gf128 as F,
    merkle::Hash,
    pcs::{commit::ProverData, ligerito::LigeritoProof},
};

/// Default Reed–Solomon inverse-rate exponent of the shared opener
/// (rate 1/2). The effective rate is the prepared Ligerito selection's
/// level-0 rate — [`Geometry::params`] takes it explicitly — and the commit
/// rate MUST equal that level-0 configuration rate: the opener queries the
/// committed codewords.
pub(super) const LOG_INV_RATE: usize = 1;

pub(super) use crate::joint::Geometry;

#[derive(Clone, Debug)]
pub(super) struct Proof {
    /// Round 0: `y = MLE[V](ζ⃗)` and the proof-of-work nonce before the
    /// `ζ` draw.
    pub ood: Option<OodRound>,
    pub ring: RingSwitchProof,
    pub ligerito: LigeritoProof,
    pub paths: [Vec<Hash>; 2],
}

/// Round 0 on the prover side, on the virtual packed witness `packed`.
/// Must run right after the statement, before any other challenge.
pub(super) fn prove_ood(
    t: &mut Blake3Transcript,
    params: Option<OodRoundParams>,
    packed: &[F],
) -> Option<OodProverClaim> {
    params.map(|params| prove_ood_round_packed(t, packed, params))
}

/// Round 0 on the verifier side: the same frame and draw, the nonce
/// checked against `params`, the prover's `y` absorbed.
pub(super) fn verify_ood(
    t: &mut Blake3Transcript,
    geometry: &Geometry,
    params: Option<OodRoundParams>,
    round: Option<&OodRound>,
) -> Result<Option<OodVerifierClaim>, Error> {
    match (params, round) {
        (None, None) => Ok(None),
        (Some(params), Some(round)) => verify_ood_round(t, geometry.packed_log(), params, round)
            .map(Some)
            .map_err(|_| Error::Invalid("Round 0 (out-of-domain sample)")),
        _ => Err(Error::Invalid(
            "Round-0 presence disagrees with Ligerito regime",
        )),
    }
}

pub(super) fn ood_parameters(
    resolved: &crate::ligerito_flock::ResolvedLigerito,
) -> Result<Option<(f64, OodRoundParams)>, Error> {
    resolved
        .ood_bits()
        .map(|bits| {
            let grinding_bits = (CompositionProfile::LAMBDA as f64 - bits).ceil().max(0.) as u32;
            if grinding_bits > MAX_DERIVED_GRINDING_BITS {
                return Err(Error::Config(
                    "Round 0 exceeds the derived grinding cap".into(),
                ));
            }
            Ok((bits, OodRoundParams { grinding_bits, extension: false, deep: None }))
        })
        .transpose()
}

pub(super) fn prove(
    t: &mut Blake3Transcript,
    geometry: &Geometry,
    statement: &Hash,
    packed: Vec<F>,
    ood: Option<&OodProverClaim>,
    resolved: &crate::ligerito_flock::ResolvedLigerito,
    data: [&ProverData; 2],
    point: &[Gf],
) -> Result<Proof, Error> {
    let oods: Vec<(&[Gf], Gf)> = ood.iter().map(|claim| claim.value.expect_base()).collect();
    let joint =
        crate::joint::opening::prove(t, geometry, statement, packed, &oods, resolved, data, point)?;
    Ok(Proof {
        ood: ood.map(|claim| claim.round.clone()),
        ring: joint.ring,
        ligerito: joint.ligerito,
        paths: joint.paths,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn verify(
    t: &mut Blake3Transcript,
    geometry: &Geometry,
    statement: &Hash,
    roots: &[Hash; 2],
    point: &[Gf],
    value: F,
    ood: Option<&OodVerifierClaim>,
    resolved: &crate::ligerito_flock::ResolvedLigerito,
    proof: &Proof,
) -> Result<(), Error> {
    let oods: Vec<(&[Gf], Gf)> = ood.iter().map(|claim| claim.value.expect_base()).collect();
    crate::joint::opening::verify(
        t,
        geometry,
        statement,
        roots,
        point,
        value,
        &oods,
        resolved,
        &proof.ring,
        &proof.ligerito,
        &proof.paths,
    )?;
    Ok(())
}
