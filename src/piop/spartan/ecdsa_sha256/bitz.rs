//! The terminal scaled claim opened through the worldfnd/BitZ scheme
//! instead of the forest: structured (`crate::bitz::chained`) when the
//! relation prepared the block geometry, else the dense virtual opening
//! (`crate::bitz::virt`).
//!
//! The claim is the one the forest path opens: over the derived grid `h`,
//! `Σ_d w(d)·h[d] ≡ target (mod q)` with `w(d) = scale·eq(d, point)` an eq
//! tensor over the bits of the native derived index `d` (`point` is the
//! inner sumcheck's evaluation point, `scale` its terminal evaluation), all
//! canonical residues of the sampled 113-bit modulus. The structured path
//! re-splits that tensor over the block grid (rows = bits `k..k+14` of `d`,
//! blocks = the other bits) and opens the transposed claim as a sum of
//! tensors against the block-layout commitment; the dense path folds the
//! claim in the native `h_layout` and transposes it cell by cell. Either
//! way the forked transcript is the opener glue's: a 32-byte tag squeezed
//! from the outer transcript seeds the scheme's own sponge, and the proof
//! carries its narg string and hint stream.

use super::{Config, F, PreparedSha256Ecdsa, Result, error, security::Sha256EcdsaSecurity};
use crate::ligerito::packed_vars;
use crate::ligerito_flock::{FlockCommitHint, ProverOod, VerifierOod};
use crate::piop::spartan::matrix::eq_table;
use crate::piop::spartan::protocol::{
    bitz_generator,
    bitz_opener::{BitZOpeningProof, fork_tag},
};
use crate::transcript::traits::Transcript;
use crate::bitz::{
    BitZParams, BitZProver, BitZVerifier, ChainedStatement, LinearClaim, Pcs,
    Root, Shape, VirtualStatement, WINDOW, build_prover,
    build_verifier, chained::LOG_ROWS,
    logarithmic::{self, LogOpener, LogStatement, MuLadder},
    split::{SplitMap, split_claim, split_params, split_rows},
};
use super::relation::DenseOpening;
use circuit::linear_map::binary::VirtualMap;
use field::RingOps;
use flock_core::pcs::commit::Commitment;
use flock_core::pcs::ligerito::LigeritoProfile;

const SESSION: &[u8] = b"bitz/sha256-ecdsa/bitz/v1";
const LOG_SESSION: &[u8] = b"bitz/sha256-ecdsa/bitz-log/v1";
const CHAINED_LOG_SESSION: &[u8] = b"bitz/sha256-ecdsa/bitz-chained-log/v1";
const CHAINED_SESSION: &[u8] = b"bitz/sha256-ecdsa/bitz-chained/v1";

fn residues(values: Vec<F>, cfg: &Config) -> Vec<u128> {
    values
        .iter()
        .map(|x| u128::from(cfg.to_integer(x)))
        .collect()
}

/// The eq tensor over `bits` of the point, scaled by `scale`, as residues.
fn scaled_eq(bits: &[F], scale: &F, cfg: &Config) -> Result<Vec<u128>> {
    Ok(eq_table(bits, cfg)
        .map_err(error)?
        .iter()
        .map(|x| u128::from(cfg.to_integer(&cfg.mul(x, scale))))
        .collect())
}

/// The native claim's row and column weights: `scale·eq(point[..t])` and
/// `eq(point[t..])` over `h_layout`.
fn native_weights(
    prepared: &PreparedSha256Ecdsa,
    point: &[F],
    scale: &F,
    cfg: &Config,
) -> Result<(Vec<u128>, Vec<u128>)> {
    let t = prepared.h_layout.row_vars;
    let rows = scaled_eq(&point[..t], scale, cfg)?;
    let cols = residues(eq_table(&point[t..], cfg).map_err(error)?, cfg);
    Ok((rows, cols))
}

/// The block grid's row and column weights: `eq(point[k..k+14])` and
/// `scale·eq(point[..k] ‖ point[k+14..])`.
fn block_weights(
    geometry: &crate::bitz::chained::ChainedGeometry,
    point: &[F],
    scale: &F,
    cfg: &Config,
) -> Result<(Vec<u128>, Vec<u128>)> {
    let (rows, cols) = block_points(geometry, point)?;
    let rows = residues(eq_table(&rows, cfg).map_err(error)?, cfg);
    let cols = scaled_eq(&cols, scale, cfg)?;
    Ok((rows, cols))
}

/// The block grid's row and column points: rows the local row's low bits
/// `point[k..k+14]` then the top `e` instance bits `point[k−e..k]`, blocks
/// the other instance bits `point[..k−e]` then the bits above
/// `point[k+14..]` (Spartan order, first coordinate the lowest index bit).
fn block_points(geometry: &crate::bitz::chained::ChainedGeometry, point: &[F]) -> Result<(Vec<F>, Vec<F>)> {
    let (k, e) = (geometry.log_instances, geometry.extra_rows);
    if point.len() < k + LOG_ROWS || e > k {
        return Err(error("the inner point is narrower than the block grid"));
    }
    let mut rows = point[k..k + LOG_ROWS].to_vec();
    rows.extend_from_slice(&point[k - e..k]);
    let mut cols = point[..k - e].to_vec();
    cols.extend_from_slice(&point[k + LOG_ROWS..]);
    Ok((rows, cols))
}

/// The claim grid, the committed grid and the ladder as the dense scheme
/// sees them.
fn dense_setup(
    prepared: &PreparedSha256Ecdsa,
    modulus: u128,
    security: &Sha256EcdsaSecurity,
) -> Result<(BitZParams, Shape, Pcs)> {
    let derived = Shape::new(prepared.h_layout.row_vars, prepared.h_layout.col_vars)
        .map_err(|e| error(format!("derived shape: {e:?}")))?;
    let committed = Shape::new(prepared.f_layout.row_vars, prepared.f_layout.col_vars)
        .map_err(|e| error(format!("committed shape: {e:?}")))?;
    let params = if prepared.split_modulus {
        split_params(&derived, modulus, bitz_generator().into())
    } else {
        BitZParams::new(derived, modulus, bitz_generator().into())
    }
    .map_err(|e| error(format!("bitz parameters: {e:?}")))?;
    let pcs = Pcs::with_security_and_work(
        &committed,
        prepared.ligerito.security(),
        LigeritoProfile::Fast,
        security.flock.clone(),
    )
    .map_err(|e| error(format!("bitz pcs: {e:?}")))?;
    Ok((
        params,
        committed,
        pcs.with_native_policy(security.native.policy()),
    ))
}

/// The dense claim as BitZ logarithmic states it: `eq(r1) ⊗ scale·eq(r2)`
/// with the point's halves reversed into that scheme's `eq` order (its first
/// coordinate is the most significant index bit, the Spartan table's the
/// least). The scale moves from the rows ([`native_weights`]) to the columns:
/// the same products, and the scheme's `(⋆)` keeps a plain `eq` table.
fn log_statement(
    prepared: &PreparedSha256Ecdsa,
    point: &[F],
    scale: &F,
    cfg: &Config,
    modulus: u128,
    target: u128,
) -> LogStatement {
    let t = prepared.h_layout.row_vars;
    let reversed = |coordinates: &[F]| {
        let mut values = residues(coordinates.to_vec(), cfg);
        values.reverse();
        values
    };
    LogStatement {
        q: modulus,
        r1: reversed(&point[..t]),
        r2: reversed(&point[t..]),
        scale: u128::from(cfg.to_integer(scale)),
        target,
    }
}

/// The dense opening's logarithmic opener: the claim grid as the dense
/// opening's, the sources' PCS without a grinding work plan (the merged
/// chain runs Flock's native grinding only), refused unless the plan asks
/// for no work beyond that native grinding.
fn dense_log_setup(
    prepared: &PreparedSha256Ecdsa,
    modulus: u128,
    security: &Sha256EcdsaSecurity,
    mu_ladder: MuLadder,
    a: Option<usize>,
    min_mu_log_bits: Option<usize>,
) -> Result<(BitZParams, Shape, LogOpener)> {
    let (params, committed, _) = dense_setup(prepared, modulus, security)?;
    let opener = planless_log_opener(
        *params.shape(),
        &committed,
        prepared.ligerito.security(),
        security,
        mu_ladder,
        a,
        min_mu_log_bits,
        prepared.lambda as usize,
    )?;
    Ok((params, committed, opener))
}

/// The logarithmic opener of a claim grid `claim` over a commitment of
/// shape `committed` under `ligerito`: the sources' PCS without a grinding
/// work plan (the merged chain runs Flock's native grinding only), refused
/// unless the plan asks for no work beyond that native grinding.
#[allow(clippy::too_many_arguments)]
fn planless_log_opener(
    claim: Shape,
    committed: &Shape,
    ligerito: &flock_core::pcs::ligerito::LigeritoSecurityConfig,
    security: &Sha256EcdsaSecurity,
    mu_ladder: MuLadder,
    a: Option<usize>,
    min_mu_log_bits: Option<usize>,
    lambda: usize,
) -> Result<LogOpener> {
    if let Some(block) = security
        .flock
        .blocks
        .iter()
        .find(|block| block.bits > block.native_bits.unwrap_or(0))
    {
        return Err(error(format!(
            "bitz log: the Flock work plan grinds {} bits beyond the native schedule at {}",
            block.bits - block.native_bits.unwrap_or(0),
            block.label
        )));
    }
    let pcs = Pcs::with_security(committed, ligerito, LigeritoProfile::Fast)
        .map_err(|e| error(format!("bitz pcs: {e:?}")))?
        .with_native_policy(security.native.policy());
    LogOpener::new_virtual(claim, pcs, ligerito.clone(), mu_ladder, a, min_mu_log_bits, true, lambda)
        .map_err(|e| error(format!("bitz log opener: {e:?}")))
}

/// The structured claim as BitZ logarithmic states it ([`block_weights`]'s
/// tensor, the halves reversed into that scheme's `eq` order, the scale on
/// the columns).
fn chained_log_statement(
    geometry: &crate::bitz::chained::ChainedGeometry,
    point: &[F],
    scale: &F,
    cfg: &Config,
    modulus: u128,
    target: u128,
) -> Result<LogStatement> {
    let reversed = |coordinates: Vec<F>| {
        let mut values = residues(coordinates, cfg);
        values.reverse();
        values
    };
    let (rows, cols) = block_points(geometry, point)?;
    Ok(LogStatement {
        q: modulus,
        r1: reversed(rows),
        r2: reversed(cols),
        scale: u128::from(cfg.to_integer(scale)),
        target,
    })
}

/// The block grid's parameters and ladder.
fn chained_setup(
    chained: &super::relation::BitZChained,
    modulus: u128,
    security: &Sha256EcdsaSecurity,
    split: bool,
) -> Result<(BitZParams, Pcs)> {
    let shape = chained
        .geometry
        .shape()
        .map_err(|e| error(format!("block shape: {e:?}")))?;
    let params = if split {
        split_params(&shape, modulus, bitz_generator().into())
    } else {
        BitZParams::new(shape, modulus, bitz_generator().into())
    }
    .map_err(|e| error(format!("bitz parameters: {e:?}")))?;
    let pcs = Pcs::with_security_and_work(
        &shape,
        chained.ligerito.security(),
        LigeritoProfile::Fast,
        security.flock.clone(),
    )
    .map_err(|e| error(format!("bitz pcs: {e:?}")))?;
    Ok((params, pcs.with_native_policy(security.native.policy())))
}

/// The opening's claim from its row and column weights: as stated, or in
/// halves on the block-diagonal grid under a split modulus.
fn opening_claim(
    prepared: &PreparedSha256Ecdsa,
    params: &BitZParams,
    rows: Vec<u128>,
    cols: Vec<u128>,
    target: u128,
) -> Result<LinearClaim> {
    if prepared.split_modulus {
        split_claim(params, &rows, &cols, target)
    } else {
        LinearClaim::new(params, rows, cols, target)
    }
    .map_err(|e| error(format!("bitz claim: {e:?}")))
}

/// The structured statement, split or not.
fn chained_statement<'a>(
    prepared: &'a PreparedSha256Ecdsa,
    chained: &super::relation::BitZChained,
    params: BitZParams,
    claim: &'a LinearClaim,
) -> Result<ChainedStatement<'a>> {
    let parts = prepared
        .map
        .chained_packed_source()
        .ok_or_else(|| error("no chain"))?;
    let tail = prepared
        .map
        .chained_packed_source_tail()
        .ok_or_else(|| error("no tail"))?;
    let build = if prepared.split_modulus { ChainedStatement::new_split } else { ChainedStatement::new };
    build(params, chained.geometry.clone(), parts, tail, prepared.map.digest(), claim)
        .map_err(|e| error(format!("bitz statement: {e:?}")))
}

/// The claim grid's shape before any split.
fn native_shape(prepared: &PreparedSha256Ecdsa) -> Result<Shape> {
    Shape::new(prepared.h_layout.row_vars, prepared.h_layout.col_vars)
        .map_err(|e| error(format!("derived shape: {e:?}")))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prove_opening<T: Transcript + Send>(
    t: &mut T,
    prepared: &PreparedSha256Ecdsa,
    hint: &FlockCommitHint,
    h_rows: &[Vec<u64>],
    point: &[F],
    scale: &F,
    cfg: &Config,
    target: u128,
    modulus: u128,
    ood: ProverOod,
    security: &Sha256EcdsaSecurity,
) -> Result<BitZOpeningProof> {
    let _scope = tracing::info_span!("ecdsa:bitz_prove").entered();
    let ood = ood.opening_claim(t, hint);
    let tag = fork_tag(t);
    let state = if let Some(chained) = &prepared.bitz {
        let (params, pcs) = chained_setup(chained, modulus, security, prepared.split_modulus)?;
        let (rows, cols) = block_weights(&chained.geometry, point, scale, cfg)?;
        let claim = opening_claim(prepared, &params, rows, cols, target)?;
        let statement = chained_statement(prepared, chained, params, &claim)?;
        let started = std::time::Instant::now();
        let derived = chained.geometry.derived_rows(&prepared.h_layout, h_rows);
        let derived = if prepared.split_modulus { split_rows(&derived) } else { derived };
        crate::bitz::trace("derived rows (block layout)", started);
        if let DenseOpening::Log { mu_ladder, a, min_mu_log_bits } = prepared.dense_opening {
            let shape = *params.shape();
            let opener = planless_log_opener(
                shape,
                &shape,
                chained.ligerito.security(),
                security,
                mu_ladder,
                a,
                min_mu_log_bits,
                prepared.lambda as usize,
            )?;
            let log = chained_log_statement(&chained.geometry, point, scale, cfg, modulus, target)?;
            let mut state = build_prover(CHAINED_LOG_SESSION, &tag);
            logarithmic::prove_virtual(
                &opener,
                &log,
                &statement,
                hint,
                &derived,
                &mut state,
                ood.as_ref().map(|claim| claim.as_claim().base().ok_or_else(|| error("BitZ-log runs over GF(2^128) only"))).transpose()?,
            )
            .map_err(|e| error(format!("bitz structured log prove: {e:?}")))?;
            return Ok(BitZOpeningProof {
                transcript: state.finish(),
                ood: ood.map(|claim| claim.round),
            });
        }
        let mut state = build_prover(CHAINED_SESSION, &tag);
        BitZProver::new(params, WINDOW)
            .prove_chained(
                &statement,
                &pcs,
                hint,
                &derived,
                &mut state,
                ood.as_ref().map(|claim| claim.as_claim()),
            )
            .map_err(|e| error(format!("bitz prove: {e:?}")))?;
        state
    } else if let DenseOpening::Log { mu_ladder, a, min_mu_log_bits } = prepared.dense_opening {
        let (params, committed, opener) =
            dense_log_setup(prepared, modulus, security, mu_ladder, a, min_mu_log_bits)?;
        let (rows, cols) = native_weights(prepared, point, scale, cfg)?;
        let claim = LinearClaim::new(&params, rows, cols, target)
            .map_err(|e| error(format!("bitz claim: {e:?}")))?;
        let statement = VirtualStatement::new(params, committed, &prepared.map, &claim)
            .map_err(|e| error(format!("bitz statement: {e:?}")))?;
        let log = log_statement(prepared, point, scale, cfg, modulus, target);
        let mut state = build_prover(LOG_SESSION, &tag);
        logarithmic::prove_virtual(
            &opener,
            &log,
            &statement,
            hint,
            h_rows,
            &mut state,
            ood.as_ref().map(|claim| claim.as_claim().base().ok_or_else(|| error("BitZ-log runs over GF(2^128) only"))).transpose()?,
        )
        .map_err(|e| error(format!("bitz log prove: {e:?}")))?;
        state
    } else {
        let (params, committed, pcs) = dense_setup(prepared, modulus, security)?;
        let (rows, cols) = native_weights(prepared, point, scale, cfg)?;
        let claim = opening_claim(prepared, &params, rows, cols, target)?;
        let mut state = build_prover(SESSION, &tag);
        let prover = BitZProver::new(params, WINDOW);
        let ood_claim = ood.as_ref().map(|claim| claim.as_claim());
        if prepared.split_modulus {
            let map = SplitMap::new(&prepared.map, &native_shape(prepared)?);
            let statement = VirtualStatement::new(params, committed, &map, &claim)
                .map_err(|e| error(format!("bitz statement: {e:?}")))?;
            let split = split_rows(h_rows);
            prover.prove_virtual(&statement, &pcs, hint, &split, &mut state, ood_claim)
        } else {
            let statement = VirtualStatement::new(params, committed, &prepared.map, &claim)
                .map_err(|e| error(format!("bitz statement: {e:?}")))?;
            prover.prove_virtual(&statement, &pcs, hint, h_rows, &mut state, ood_claim)
        }
        .map_err(|e| error(format!("bitz prove: {e:?}")))?;
        state
    };
    Ok(BitZOpeningProof {
        transcript: state.finish(),
        ood: ood.map(|claim| claim.round),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn verify_opening<T: Transcript + Send>(
    t: &mut T,
    prepared: &PreparedSha256Ecdsa,
    commitment: &Commitment,
    proof: &BitZOpeningProof,
    point: &[F],
    scale: &F,
    cfg: &Config,
    target: u128,
    modulus: u128,
    ood: VerifierOod,
    security: &Sha256EcdsaSecurity,
) -> Result<()> {
    let _scope = tracing::info_span!("ecdsa:bitz_verify").entered();
    let committed = prepared
        .bitz
        .as_ref()
        .map_or(&prepared.f_layout, |chained| &chained.layout);
    let ood = ood
        .opening_claim(t, packed_vars(committed), proof.ood.as_ref())
        .map_err(|e| error(format!("{e:?}")))?;
    let tag = fork_tag(t);
    if let Some(chained) = &prepared.bitz {
        let (params, pcs) = chained_setup(chained, modulus, security, prepared.split_modulus)?;
        let (rows, cols) = block_weights(&chained.geometry, point, scale, cfg)?;
        let claim = opening_claim(prepared, &params, rows, cols, target)?;
        let statement = chained_statement(prepared, chained, params, &claim)?;
        if let DenseOpening::Log { mu_ladder, a, min_mu_log_bits } = prepared.dense_opening {
            let shape = *params.shape();
            let opener = planless_log_opener(
                shape,
                &shape,
                chained.ligerito.security(),
                security,
                mu_ladder,
                a,
                min_mu_log_bits,
                prepared.lambda as usize,
            )?;
            let log = chained_log_statement(&chained.geometry, point, scale, cfg, modulus, target)?;
            let state = build_verifier(CHAINED_LOG_SESSION, &tag, &proof.transcript);
            return logarithmic::verify_virtual(
                &opener,
                &log,
                &statement,
                &commitment.root,
                state,
                ood.as_ref().map(|claim| claim.as_claim().base().ok_or_else(|| error("BitZ-log runs over GF(2^128) only"))).transpose()?,
            )
            .map_err(|e| error(format!("bitz structured log verify: {e:?}")));
        }
        let state = build_verifier(CHAINED_SESSION, &tag, &proof.transcript);
        BitZVerifier::new(params, WINDOW)
            .verify_chained(
                &statement,
                &pcs,
                Root(commitment.root),
                state,
                ood.as_ref().map(|claim| claim.as_claim()),
            )
            .map_err(|e| error(format!("bitz verify: {e:?}")))
    } else if let DenseOpening::Log { mu_ladder, a, min_mu_log_bits } = prepared.dense_opening {
        let (params, committed, opener) =
            dense_log_setup(prepared, modulus, security, mu_ladder, a, min_mu_log_bits)?;
        let (rows, cols) = native_weights(prepared, point, scale, cfg)?;
        let claim = LinearClaim::new(&params, rows, cols, target)
            .map_err(|e| error(format!("bitz claim: {e:?}")))?;
        let statement = VirtualStatement::new(params, committed, &prepared.map, &claim)
            .map_err(|e| error(format!("bitz statement: {e:?}")))?;
        let log = log_statement(prepared, point, scale, cfg, modulus, target);
        let state = build_verifier(LOG_SESSION, &tag, &proof.transcript);
        logarithmic::verify_virtual(
            &opener,
            &log,
            &statement,
            &commitment.root,
            state,
            ood.as_ref().map(|claim| claim.as_claim().base().ok_or_else(|| error("BitZ-log runs over GF(2^128) only"))).transpose()?,
        )
        .map_err(|e| error(format!("bitz log verify: {e:?}")))
    } else {
        let (params, committed, pcs) = dense_setup(prepared, modulus, security)?;
        let (rows, cols) = native_weights(prepared, point, scale, cfg)?;
        let claim = opening_claim(prepared, &params, rows, cols, target)?;
        let state = build_verifier(SESSION, &tag, &proof.transcript);
        let verifier = BitZVerifier::new(params, WINDOW);
        let ood_claim = ood.as_ref().map(|claim| claim.as_claim());
        if prepared.split_modulus {
            let map = SplitMap::new(&prepared.map, &native_shape(prepared)?);
            let statement = VirtualStatement::new(params, committed, &map, &claim)
                .map_err(|e| error(format!("bitz statement: {e:?}")))?;
            verifier.verify_virtual(&statement, &pcs, Root(commitment.root), state, ood_claim)
        } else {
            let statement = VirtualStatement::new(params, committed, &prepared.map, &claim)
                .map_err(|e| error(format!("bitz statement: {e:?}")))?;
            verifier.verify_virtual(&statement, &pcs, Root(commitment.root), state, ood_claim)
        }
        .map_err(|e| error(format!("bitz verify: {e:?}")))
    }
}
