//! One ring switch and one Ligerito continuation over the virtual
//! concatenation of two committed witnesses, with two-root authentication:
//! every opened level-0 row is checked against both Merkle roots, and the
//! virtual witness's public zero lanes against zero.
//!
//! Out-of-domain claims `MLE[V](z) = y` on the virtual witness (each
//! commitment's Round 0, embedded with [`Geometry::embed_packed_point`]) ride
//! the opening: one batching draw `η` per claim adds `η·eq(·, z)` to the
//! Ligerito basis and `η·y` to its target.
use super::{Error, Geometry, Gf};
use crate::{
    ligerito::{RingSwitchProof, ring_switch_prove_with, ring_switch_verify},
    ligerito_flock::{ResolvedLigerito, ZincChallenger, add_ood_basis, ood_residual_evals},
    transcript::traits::Transcript,
};
use flock_core::{
    field::Gf128 as F,
    merkle::{self, Hash},
    pcs::{
        commit::ProverData,
        ligerito::{self, LigeritoProof, RecursiveProof},
    },
};

/// The opening's messages: the ring switch, the Ligerito continuation, and
/// one level-0 Merkle multiproof per root.
#[derive(Clone, Debug)]
pub(crate) struct Proof {
    pub ring: RingSwitchProof,
    pub ligerito: LigeritoProof,
    pub paths: [Vec<Hash>; 2],
}

fn sample_padding(t: &mut impl Transcript, geometry: &Geometry) -> Vec<(Vec<Gf>, Gf)> {
    t.absorb_slice(b"hybrid/zero-padding/three-equality-bases/v1");
    let point = (0..geometry.packed_log())
        .map(|_| t.get_field_challenge(&()))
        .collect();
    let eta = t.get_field_challenge(&());
    geometry.padding_bases(point, eta)
}

/// `oods`: out-of-domain claims `(z, y)` on the virtual witness, batched in
/// order. `point`: the bit-level point of the joint sumcheck.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prove(
    t: &mut (impl Transcript + Send),
    geometry: &Geometry,
    statement: &Hash,
    packed: Vec<F>,
    oods: &[(&[Gf], Gf)],
    resolved: &ResolvedLigerito,
    data: [&ProverData; 2],
    point: &[Gf],
) -> Result<Proof, Error> {
    let ring_scope = tracing::info_span!("op:ring_switch").entered();
    // flock's packed words are bit-compatible with `Gf`: the ring switch
    // reads them in place and writes the basis in flock's element type (no
    // 2^m-element conversion pass either way).
    let (ring, mut basis, mut target) =
        ring_switch_prove_with(t, &packed, &point[7..], |value| value);
    drop(ring_scope);
    let basis_scope = tracing::info_span!("op:extra_bases").entered();
    // Batch the out-of-domain claims into the same opening: one draw each
    // adds `η·eq(·, z)` to the basis and `η·y` to the target.
    for &(z, y) in oods {
        let eta: Gf = t.get_field_challenge(&());
        add_ood_basis(&mut basis, &packed, z, eta, None);
        target += eta * y;
    }
    // Sample after all ring-switch messages. The authenticated target of this
    // independent claim is zero; a nonzero padded message cannot be discarded.
    for (point, scale) in sample_padding(t, geometry) {
        add_ood_basis(&mut basis, &packed, &point, scale, None);
    }
    drop(basis_scope);
    let _lig_scope = tracing::info_span!("op:ligerito").entered();
    let pc = resolved.prover();
    let mut paths = [Vec::new(), Vec::new()];
    let proof = ligerito::recursive_prover_with_basis_initial(
        &pc,
        packed,
        basis,
        target,
        *statement,
        |positions, lanes, queries| {
            let mut rows = vec![vec![F::ZERO; lanes]; queries.len()];
            for branch in 0..2 {
                let width = 1 << geometry.lane_logs[branch];
                let start = geometry.offset(branch);
                for (row, &q) in rows.iter_mut().zip(queries) {
                    row[start..start + width]
                        .copy_from_slice(&data[branch].codeword[q * width..(q + 1) * width]);
                }
                paths[branch] =
                    merkle::merkle_multi_proof(&data[branch].merkle_tree, positions, queries);
            }
            RecursiveProof {
                opened_rows: rows,
                merkle_proof: Vec::new(),
            }
        },
        &mut ZincChallenger(t),
    );
    Ok(Proof {
        ring,
        ligerito: proof,
        paths,
    })
}

/// The verifier of [`prove`], on the proof's parts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify(
    t: &mut (impl Transcript + Send),
    geometry: &Geometry,
    statement: &Hash,
    roots: &[Hash; 2],
    point: &[Gf],
    value: F,
    oods: &[(&[Gf], Gf)],
    resolved: &ResolvedLigerito,
    ring: &RingSwitchProof,
    ligerito_proof: &LigeritoProof,
    paths: &[Vec<Hash>; 2],
) -> Result<(), Error> {
    let (eq_r2, mut target) = ring_switch_verify(t, ring, value, &point[..7])
        .map_err(|_| Error::Invalid("ring switch"))?;
    let etas: Vec<Gf> = oods
        .iter()
        .map(|&(_, y)| {
            let eta: Gf = t.get_field_challenge(&());
            target += eta * y;
            eta
        })
        .collect();
    let padding = sample_padding(t, geometry);
    let vc = resolved.verifier();
    // Deeper levels take explicit out-of-domain samples and grind their
    // fold challenges (tapered one bit per round, as in flock's prover);
    // level 0's binding is Round 0. flock's verifier consumes both
    // vectors exactly and rejects leftovers; the counts are fixed here as
    // well so a malformed proof fails on shape, not deep inside.
    let expected_ood_values: usize = vc.ood_samples.iter().skip(1).sum();
    let level_ks = std::iter::once(vc.initial_k).chain(vc.recursive_ks.iter().copied());
    let expected_fold_nonces: usize = vc
        .fold_grinding_bits
        .iter()
        .zip(level_ks)
        .map(|(&bits, k)| (0..k).filter(|&j| bits.saturating_sub(j) > 0).count())
        .sum();
    if ligerito_proof.recursive_roots.len() != vc.recursive_steps
        || ligerito_proof.recursive_proofs.len() + 1 != vc.recursive_steps
        || ligerito_proof.grinding_nonces.len() != vc.recursive_steps + 1
        || ligerito_proof.ood_values.len() != expected_ood_values
        || ligerito_proof.fold_grinding_nonces.len() != expected_fold_nonces
    {
        return Err(Error::Invalid("Ligerito proof shape"));
    }
    let valid = ligerito::recursive_verifier_with_basis_initial(
        &vc,
        ligerito_proof,
        geometry.packed_log(),
        target,
        statement,
        |prefix, log_y| {
            let suffix_point = &point[7..];
            let prefix_ta = flock_core::pcs::ring_switch::eval_rs_eq_prefix(suffix_point, prefix);
            let mut out = flock_core::pcs::ring_switch::eval_rs_eq_finish_from_prefix_binary_q_all(
                &prefix_ta,
                &suffix_point[prefix.len()..],
                &eq_r2,
            );
            for (&(z, _), &eta) in oods.iter().zip(&etas) {
                for (slot, term) in out
                    .iter_mut()
                    .zip(ood_residual_evals(prefix, log_y, z, eta))
                {
                    *slot += term;
                }
            }
            for (point, scale) in &padding {
                for (slot, term) in out
                    .iter_mut()
                    .zip(ood_residual_evals(prefix, log_y, point, *scale))
                {
                    *slot += term;
                }
            }
            out
        },
        |positions, lanes, queries, opening| {
            if !opening.merkle_proof.is_empty()
                || lanes != geometry.lanes()
                || opening.opened_rows.len() != queries.len()
                || opening.opened_rows.iter().any(|r| r.len() != lanes)
            {
                return false;
            }
            let verify_branch = |branch: usize| -> bool {
                let start = geometry.offset(branch);
                let width = 1usize << geometry.lane_logs[branch];
                let end = start + width;
                let half_end = start + lanes / 2;
                let leaf_bytes = width * 16;
                let mut flat = Vec::with_capacity(opening.opened_rows.len() * leaf_bytes);
                for row in &opening.opened_rows {
                    // Authentication of both real slices AND every public zero lane.
                    if row[end..half_end].iter().any(|&x| x != F::ZERO) {
                        return false;
                    }
                    for word in &row[start..end] {
                        flat.extend_from_slice(&word.lo.to_le_bytes());
                        flat.extend_from_slice(&word.hi.to_le_bytes());
                    }
                }
                let leaves: Vec<&[u8]> = flat.chunks_exact(leaf_bytes).collect();
                let hashes = merkle::hash_leaves_apart(&leaves, vc.merkle_hash);
                merkle::verify_merkle_multi_proof(
                    &roots[branch],
                    positions,
                    queries,
                    &hashes,
                    &paths[branch],
                    vc.merkle_hash,
                )
            };
            #[cfg(feature = "parallel")]
            if rayon::current_num_threads() > 1 {
                let (ok0, ok1) = rayon::join(|| verify_branch(0), || verify_branch(1));
                return ok0 && ok1;
            }
            verify_branch(0) && verify_branch(1)
        },
        &mut ZincChallenger(t),
    );
    if valid {
        Ok(())
    } else {
        Err(Error::Invalid("two-root Ligerito opening"))
    }
}
