//! A demonstration relation with a witness lookup: per gate, bytes `a`, `b`,
//! `c` and a 16-bit `d` with
//!
//! ```text
//!   a · b = d            (Spartan, integer R1CS)
//!   (a, b, c) ∈ XOR_8    (lookup: a + 2^8 b + 2^16 c is an entry of the
//!                         8-bit XOR table, i.e. c = a ⊕ b)
//! ```
//!
//! The integer assignment is `[e0 | a | b | c | d | 0 | 0 | 0]`; every gate
//! commits its 40 bits in 64 physical slots (`a` 0..8, `b` 8..16, `c` 16..24,
//! `d` 24..40). Padding gates are all-zero, which satisfies both parts.

use std::borrow::Cow;

use circuit::linear_map::CscMatrix;
use flock_core::pcs::{commit::Commitment, ligerito::ProverConfig as LigProverConfig};

use crate::{bitz::Shape, pcs::IntegerMatrixLayout};

use super::{
    matrix::ConstraintMatrices,
    profile::{IopInstanceFacts, IopSecurityParams},
    protocol::{
        BindingHasher, BlockTable, Domains, FieldConfig, Kernel, LookupColumn, LookupSpec,
        LookupTableKind, MatrixSource, PiopWitness, ProtocolError, RelationSpec, SlotRange,
    },
};
use crate::piop::lookup::{LookupTable, XorTable};

const BINDING_DOMAIN: &[u8] = b"bitz/spartan-xor-mul-lookup/assignment/v1";
const ASSIGNMENT_BLOCK_ORDER: &[u8] = b"e0|a|b|c|d|zero|zero|zero";
const SLOT_VARS: usize = 6;
const SELECTOR_VARS: usize = 3;
const LOGICAL_BLOCKS: usize = 5;
/// `(first slot, bit count)` of blocks 1..=4.
const BLOCKS: [(usize, usize); 4] = [(0, 8), (8, 8), (16, 8), (24, 16)];

static XOR_MUL_DOMAINS: Domains = Domains {
    statement_tag: b"xor-mul-lookup-statement",
    prime_sampling: b"bitz/spartan-xor-mul-lookup/runtime-prime/v1",
    initial_grinding: b"bitz/spartan-xor-mul-lookup/grinding/initial/v1",
    piop_grinding: b"bitz/spartan-xor-mul-lookup/grinding/piop/v1",
    terminal_grinding: b"bitz/spartan-xor-mul-lookup/grinding/terminal/v1",
    bitified_claim: b"bitz/spartan-xor-mul-lookup/bitified-claim/v1",
    claim_tag: b"",
    reduction_grinding: b"",
    reduction_prime: b"",
    scopes: crate::protocol_scopes!("xor-mul-lookup"),
};

/// The relation's public shape: `2^gate_vars` gates.
#[derive(Clone, Debug)]
pub struct XorMulLayout {
    gate_vars: usize,
    lookup: LookupSpec,
}

impl XorMulLayout {
    pub fn new(gate_vars: usize) -> Result<Self, ProtocolError> {
        let layout = Self {
            gate_vars,
            lookup: LookupSpec {
                table: LookupTableKind::Xor(XorTable { bits: 8 }),
                columns: vec![LookupColumn {
                    terms: vec![(1, 1), (2, 1 << 8), (3, 1 << 16)],
                }],
            },
        };
        layout.validate_geometry()?;
        Ok(layout)
    }

    pub const fn capacity(&self) -> usize {
        1 << self.gate_vars
    }

    pub const fn bitz_params(&self) -> IntegerMatrixLayout {
        let s = self.gate_vars / 2;
        IntegerMatrixLayout {
            row_vars: SLOT_VARS + self.gate_vars - s,
            col_vars: s,
        }
    }

    /// `(b, c)` of bit slot `slot` of gate `gate` (slot-major).
    pub const fn cell(&self, slot: usize, gate: usize) -> (usize, usize) {
        let s = self.gate_vars / 2;
        (
            (slot << (self.gate_vars - s)) | (gate >> s),
            gate & ((1 << s) - 1),
        )
    }
}

/// The witness: the logical integer assignment (five blocks).
#[derive(Clone, Debug)]
pub struct XorMulWitness {
    gate_vars: usize,
    assignment: Vec<u64>,
}

impl XorMulWitness {
    /// Honest witness for the given `(a, b)` pairs, zero-padded.
    pub fn new(layout: &XorMulLayout, pairs: &[(u8, u8)]) -> Result<Self, ProtocolError> {
        Self::from_values(
            layout,
            pairs
                .iter()
                .map(|&(a, b)| (a, b, a ^ b, u16::from(a) * u16::from(b))),
        )
    }

    /// Arbitrary `(a, b, c, d)` values (tests build dishonest witnesses).
    pub fn from_values(
        layout: &XorMulLayout,
        values: impl ExactSizeIterator<Item = (u8, u8, u8, u16)>,
    ) -> Result<Self, ProtocolError> {
        let capacity = layout.capacity();
        if values.len() > capacity {
            return Err(ProtocolError::RelationWitnessLayoutMismatch);
        }
        let mut assignment = vec![0u64; LOGICAL_BLOCKS * capacity];
        assignment[0] = 1;
        for (gate, (a, b, c, d)) in values.enumerate() {
            assignment[capacity + gate] = u64::from(a);
            assignment[2 * capacity + gate] = u64::from(b);
            assignment[3 * capacity + gate] = u64::from(c);
            assignment[4 * capacity + gate] = u64::from(d);
        }
        Ok(Self {
            gate_vars: layout.gate_vars,
            assignment,
        })
    }

    /// The committed bit rows.
    pub fn bit_rows(&self, layout: &XorMulLayout) -> Vec<Vec<u64>> {
        let params = layout.bitz_params();
        let words = params.rows().div_ceil(64);
        let mut rows = vec![vec![0u64; words]; params.cols()];
        let capacity = layout.capacity();
        for (block, &(slot_start, _)) in BLOCKS.iter().enumerate() {
            let values = &self.assignment[(block + 1) * capacity..(block + 2) * capacity];
            for (gate, &value) in values.iter().enumerate() {
                let mut bits = value;
                while bits != 0 {
                    let slot = slot_start + bits.trailing_zeros() as usize;
                    let (b, c) = layout.cell(slot, gate);
                    rows[c][b / 64] |= 1 << (b % 64);
                    bits &= bits - 1;
                }
            }
        }
        rows
    }
}

fn selector_rows(capacity: usize, block: usize) -> Vec<Vec<(usize, bool)>> {
    (0..capacity)
        .map(|row| vec![(block * capacity + row, true)])
        .collect()
}

impl RelationSpec for XorMulLayout {
    type Coefficient = bool;
    type Witness = XorMulWitness;
    type Map = circuit::linear_map::binary::PreparedVirtualMap;

    fn domains(&self) -> &'static Domains {
        &XOR_MUL_DOMAINS
    }

    fn committed_layout(&self) -> IntegerMatrixLayout {
        self.bitz_params()
    }

    fn gate_vars(&self) -> usize {
        self.gate_vars
    }

    fn instance_facts(&self) -> IopInstanceFacts {
        let p = self.bitz_params();
        IopInstanceFacts {
            // |a·b − d| < 2^17.
            defect_log2_bound: 17,
            lift_arity_log2: p.row_vars as u32,
            opening_t: p.row_vars as u32,
            direct_opening: true,
            tau_arity: self.gate_vars as u32,
            piop_degree: 3,
            step50_magnitude_log2: 0,
        }
    }

    fn matrices(&self) -> Result<MatrixSource<bool>, ProtocolError> {
        let capacity = self.capacity();
        let columns = LOGICAL_BLOCKS * capacity;
        let matrix = |block| {
            CscMatrix::try_from_rows(columns, selector_rows(capacity, block))
                .map_err(ProtocolError::relation)
        };
        let matrices = ConstraintMatrices::new(matrix(1)?, matrix(2)?, matrix(4)?)
            .map_err(ProtocolError::relation)?;
        MatrixSource::skeleton(matrices)
    }

    fn validate_geometry(&self) -> Result<(), ProtocolError> {
        let p = self.bitz_params();
        if self.gate_vars < 2 || Shape::new(p.row_vars, p.col_vars).is_err() {
            return Err(ProtocolError::InvalidBitzParameters);
        }
        Ok(())
    }

    fn block_table(&self) -> BlockTable {
        let mut blocks = vec![None; 1 << SELECTOR_VARS];
        for (i, &(bit_slot_start, bit_count)) in BLOCKS.iter().enumerate() {
            blocks[i + 1] = Some(SlotRange {
                bit_slot_start,
                bit_count,
            });
        }
        BlockTable::new(SELECTOR_VARS, blocks).expect("the xor-mul block table is complete")
    }

    fn kernel(&self) -> Kernel {
        Kernel::Plain
    }

    fn check_witness(&self, witness: &XorMulWitness) -> Result<(), ProtocolError> {
        if witness.gate_vars != self.gate_vars
            || witness.assignment.len() != LOGICAL_BLOCKS * self.capacity()
        {
            return Err(ProtocolError::RelationWitnessLayoutMismatch);
        }
        Ok(())
    }

    fn assignment_binding(
        &self,
        commitment: &Commitment,
        security: &IopSecurityParams,
        _ligerito: &LigProverConfig,
    ) -> Result<[u8; 32], ProtocolError> {
        let p = self.bitz_params();
        super::protocol::bind_assignment(
            BINDING_DOMAIN,
            ASSIGNMENT_BLOCK_ORDER,
            commitment,
            security,
            |hasher| {
                hasher.usizes(&[self.gate_vars, SLOT_VARS, p.row_vars, p.col_vars])?;
                hasher.bytes(&self.lookup.table.label());
                Ok(())
            },
        )
    }

    fn hash_bridge_constants(&self, hasher: &mut BindingHasher) -> Result<(), ProtocolError> {
        let p = self.bitz_params();
        hasher.usizes(&[self.gate_vars, SLOT_VARS, p.row_vars, p.col_vars])?;
        hasher.bytes(&self.lookup.table.label());
        Ok(())
    }

    fn piop_witness<'w>(
        &self,
        witness: &'w XorMulWitness,
        _config: &FieldConfig,
    ) -> Result<PiopWitness<'w>, ProtocolError> {
        let capacity = self.capacity();
        let w = &witness.assignment;
        Ok(PiopWitness::Native {
            az: Cow::Borrowed(&w[capacity..2 * capacity]),
            bz: Cow::Borrowed(&w[2 * capacity..3 * capacity]),
            cz: Cow::Borrowed(&w[4 * capacity..5 * capacity]),
            assignment: w,
            constant_prefix: None,
        })
    }

    fn lookup(&self) -> Option<&LookupSpec> {
        Some(&self.lookup)
    }

    fn lookup_assignment(&self, witness: &XorMulWitness) -> Result<Vec<u128>, ProtocolError> {
        let mut assignment: Vec<u128> = witness.assignment.iter().map(|v| u128::from(*v)).collect();
        assignment.resize(self.capacity() << SELECTOR_VARS, 0);
        Ok(assignment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        piop::spartan::protocol::{self, PreparedRelation, Proof},
        transcript::Blake3Transcript,
    };

    const GATE_VARS: usize = 15;

    fn pairs(n: usize, seed: u64) -> Vec<(u8, u8)> {
        let mut state = seed | 1;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state as u8, (state >> 8) as u8)
            })
            .collect()
    }

    fn prove(
        prepared: &PreparedRelation<XorMulLayout>,
        witness: &XorMulWitness,
    ) -> (flock_core::pcs::commit::Commitment, Result<Proof, ProtocolError>) {
        let hint = protocol::commit(prepared, witness.bit_rows(prepared.prefix().layout())).unwrap();
        let proof = protocol::prove(&mut Blake3Transcript::new(), prepared, witness, &hint);
        (hint.commitment, proof)
    }

    fn verify(
        prepared: &PreparedRelation<XorMulLayout>,
        commitment: &flock_core::pcs::commit::Commitment,
        proof: &Proof,
    ) -> Result<(), ProtocolError> {
        protocol::verify(&mut Blake3Transcript::new(), prepared, commitment, proof)
    }

    #[test]
    fn xor_mul_lookup_roundtrips() {
        let _env = crate::utils::QUAD_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        let witness = XorMulWitness::new(&layout, &pairs(30_000, 1)).unwrap();
        let prepared = PreparedRelation::new(layout).unwrap();
        let (commitment, proof) = prove(&prepared, &witness);
        let proof = proof.unwrap();
        verify(&prepared, &commitment, &proof).unwrap();
        let lookup = proof.lookup().expect("a lookup part");
        let security = prepared.security();
        let q_bits = 128 - security.projection_min.leading_zeros() as usize;
        let beta_bits = crate::piop::lookup::beta_grinding_bits(
            security.lambda,
            1 << GATE_VARS,
            1 << 16,
            q_bits,
        );
        eprintln!(
            "xor-mul-lookup 2^{GATE_VARS}: proof {} B (lookup part {} B), q ≥ 2^{}, beta grinding {} bits (nonce {})",
            proof.size_bytes(security),
            lookup.size_bytes(),
            q_bits - 1,
            beta_bits,
            lookup.logup.beta_nonce,
        );
        let joint = &lookup.joint;
        eprintln!(
            "  lookup part: logup-gkr {} B, merge sumcheck {} B, multiplicity folds+forest {} B; \
             joint opening (both commitments): sumcheck {} B, ring switch {} B, ligerito {} B, \
             level-0 paths {} + {} B",
            lookup.logup.payload_elements() * 16,
            lookup.merge.round_polynomials.len() * 48,
            lookup.multiplicity_gkr.narg_string.len(),
            16 * (2 * joint.sumcheck_rounds.len() + 1),
            16 * joint.ring.s_v.len(),
            joint.ligerito.size_bytes(),
            32 * joint.paths[0].len(),
            32 * joint.paths[1].len(),
        );
    }

    #[test]
    fn xor_mul_lookup_rejects_tampering() {
        let _env = crate::utils::QUAD_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        let witness = XorMulWitness::new(&layout, &pairs(1000, 2)).unwrap();
        let prepared = PreparedRelation::new(layout).unwrap();
        let (commitment, proof) = prove(&prepared, &witness);
        let proof = proof.unwrap();

        // The lookup part stripped.
        let (prefix, reduction, bitz) = proof.clone().into_parts();
        let stripped = Proof::from_parts(prefix, reduction, bitz);
        assert!(matches!(
            verify(&prepared, &commitment, &stripped),
            Err(ProtocolError::LookupProofShape)
        ));

        // A column evaluation, a merge round, the multiplicity root, the
        // beta nonce.
        let mut bad = proof.clone();
        {
            let lookup = bad.lookup_mut().unwrap();
            lookup.logup.column_evaluations[0] = lookup.merge.round_polynomials[0][0];
        }
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        {
            let lookup = bad.lookup_mut().unwrap();
            let round = &mut lookup.merge.round_polynomials[3];
            round.swap(1, 2);
        }
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        bad.lookup_mut().unwrap().commitment.root[0] ^= 1;
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        bad.lookup_mut().unwrap().logup.beta_nonce ^= 1;
        assert!(verify(&prepared, &commitment, &bad).is_err());

        // The joint opening: the multiplicity folds and forest, the joint
        // sumcheck, the multiplicity tree's level-0 path, a level-0 row.
        let mut bad = proof.clone();
        bad.lookup_mut().unwrap().multiplicity_gkr.narg_string[40] ^= 1;
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        {
            let joint = &mut bad.lookup_mut().unwrap().joint;
            joint.sumcheck_rounds[3].swap(0, 1);
        }
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        bad.lookup_mut().unwrap().joint.paths[1][0][0] ^= 1;
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        {
            let rows = &mut bad.lookup_mut().unwrap().joint.ligerito.initial_proof.opened_rows;
            let last = rows[0].len() - 1;
            rows[0][last] = rows[0][last] + crate::poly::univariate::binary_gf128::Gf128::one();
        }
        assert!(verify(&prepared, &commitment, &bad).is_err());

        let mut bad = proof.clone();
        bad.lookup_mut().unwrap().joint.ligerito.initial_proof.opened_rows[0].pop();
        assert!(matches!(
            verify(&prepared, &commitment, &bad),
            Err(ProtocolError::LookupProofShape)
        ));

        if proof.lookup().unwrap().multiplicity_ood.is_some() {
            let mut bad = proof.clone();
            let round = bad.lookup_mut().unwrap().multiplicity_ood.as_mut().unwrap();
            round.y = round.y + crate::poly::univariate::binary_gf128::Gf128::one();
            assert!(verify(&prepared, &commitment, &bad).is_err());
        }
    }

    #[test]
    fn xor_mul_lookup_prover_refuses_off_table_witnesses() {
        let _env = crate::utils::QUAD_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        // c ≠ a ⊕ b at one gate, a · b = d everywhere.
        let values = (0..100u16).map(|i| {
            let (a, b) = (i as u8, (3 * i) as u8);
            let c = if i == 57 { a ^ b ^ 1 } else { a ^ b };
            (a, b, c, u16::from(a) * u16::from(b))
        });
        let witness = XorMulWitness::from_values(&layout, values).unwrap();
        let prepared = PreparedRelation::new(layout).unwrap();
        let (_, proof) = prove(&prepared, &witness);
        assert!(matches!(
            proof,
            Err(ProtocolError::Lookup(crate::piop::lookup::LookupError::ValueNotInTable {
                column: 0,
                row: 57
            }))
        ));
    }

    /// A malicious prover holding a witness with `c ≠ a ⊕ b` at one gate
    /// completes a proof instead of refusing; the verifier must reject it.
    #[test]
    fn xor_mul_lookup_verifier_rejects_forged_off_table_proofs() {
        use crate::piop::{lookup::LookupError, spartan::protocol::lookup::cheat};

        let _env = crate::utils::QUAD_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        let values = |bad_gate: Option<u16>| {
            (0..1000u16).map(move |i| {
                let (a, b) = (i as u8, (7 * i + 3) as u8);
                let c = if Some(i) == bad_gate { a ^ b ^ 0x40 } else { a ^ b };
                (a, b, c, u16::from(a) * u16::from(b))
            })
        };
        let bad = XorMulWitness::from_values(&layout, values(Some(57))).unwrap();
        let honest = XorMulWitness::from_values(&layout, values(None)).unwrap();
        let honest_assignment = layout.lookup_assignment(&honest).unwrap();
        let prepared = PreparedRelation::new(layout).unwrap();

        // 1. The off-table value is left out of the multiplicities; LogUp runs
        //    on the committed columns. The two fraction trees disagree.
        {
            let _cheat = cheat::drop_off_table();
            let (commitment, proof) = prove(&prepared, &bad);
            let proof = proof.expect("the cheating prover completes its proof");
            assert!(matches!(
                verify(&prepared, &commitment, &proof),
                Err(ProtocolError::Lookup(LookupError::RootMismatch))
            ));
        }

        // 2. LogUp and the claim merge run on the honest assignment (c = a ⊕ b
        //    everywhere), so every lookup check passes; the commitment holds
        //    the bad witness, and the opening of the merged claim fails.
        {
            let _cheat = cheat::substitute_assignment(honest_assignment);
            let (commitment, proof) = prove(&prepared, &bad);
            let proof = proof.expect("the cheating prover completes its proof");
            let error = verify(&prepared, &commitment, &proof).unwrap_err();
            assert!(
                !matches!(
                    error,
                    ProtocolError::Lookup(_) | ProtocolError::LookupProofShape
                ),
                "the lookup checks pass and the opening rejects, got {error:?}"
            );
        }

        // The same bad witness with no deviation: the honest prover refuses.
        let (_, proof) = prove(&prepared, &bad);
        assert!(matches!(
            proof,
            Err(ProtocolError::Lookup(LookupError::ValueNotInTable { column: 0, row: 57 }))
        ));
    }

    #[test]
    fn xor_mul_lookup_security_report_lists_the_lookup_terms() {
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        let prepared = PreparedRelation::new(layout).unwrap();
        let security = prepared.security();
        let accounting = &security.accounting;
        for term in &accounting.terms {
            eprintln!(
                "  {:36} {:7.2} bits (grinding {})",
                term.name, term.bits, term.grinding_bits
            );
        }
        let term = |name: &str| {
            accounting
                .terms
                .iter()
                .find(|term| term.name == name)
                .unwrap_or_else(|| panic!("missing term {name}"))
        };
        for name in [
            "lookup:beta-draw",
            "lookup:gkr-round",
            "lookup:gkr-batch",
            "lookup:gkr-fold",
            "lookup:merge-batch",
            "lookup:merge-round",
            "lookup:multiplicity-fold-point",
            "lookup:multiplicity-gkr-round",
            "lookup:multiplicity-gkr-close",
            "lookup:joint-claim-batch",
            "lookup:joint-sumcheck-round",
            "lookup:joint-ring-switch",
            "lookup:joint-padding-check",
        ] {
            assert!(term(name).bits >= f64::from(security.lambda), "{name}");
        }
        if security.ood.is_some() {
            assert_eq!(
                term("lookup:multiplicity-ood-draw").bits,
                term("step0:ood-draw").bits
            );
            term("lookup:joint-ood-batch");
        }
        // The β term carries exactly the grinding the protocol runs: q ≥
        // 2^(b−1), 2^15 lookups into a 2^16-entry table.
        let modulus_bits = security.projection_min.ilog2() as usize + 1;
        let beta = crate::piop::lookup::beta_grinding_bits(
            security.lambda,
            1 << GATE_VARS,
            1 << 16,
            modulus_bits,
        );
        assert_eq!(term("lookup:beta-draw").grinding_bits, beta);
        let raw = (modulus_bits - 1) as f64 - (((1u64 << GATE_VARS) + (1 << 16)) as f64).log2();
        assert!((term("lookup:beta-draw").bits - raw - f64::from(beta)).abs() < 1e-9);
        assert!(accounting.controllable_bits() >= f64::from(security.lambda));
    }

    #[test]
    fn a_lookup_relation_refuses_a_gf256_or_beep_ligerito_selection() {
        // The joint opening of the relation's commitment and the
        // multiplicities' runs Flock's Ligerito over GF(2^128) only.
        let prepare = |selection| {
            PreparedRelation::new_with_profile_and_ligerito::<crate::piop::spartan::Lambda100>(
                XorMulLayout::new(GATE_VARS).unwrap(),
                selection,
            )
        };
        use crate::ligerito_flock::LigeritoSelection;
        assert!(prepare(LigeritoSelection::CustomJohnson { log_inv_rate: 1, initial_k: 4 }).is_ok());
        assert!(matches!(
            prepare(LigeritoSelection::CustomJohnsonExt { log_inv_rate: 1, initial_k: 4 }),
            Err(ProtocolError::UnsupportedLookup)
        ));
        assert!(matches!(
            prepare(LigeritoSelection::BEEP),
            Err(ProtocolError::UnsupportedLookup)
        ));
    }

    #[test]
    fn relations_without_lookups_reject_lookup_parts() {
        // A proof with a lookup part is rejected by the virtual/reduced
        // paths' guard: prove_piop refuses lookup relations outright.
        let layout = XorMulLayout::new(GATE_VARS).unwrap();
        let prefix = protocol::PreparedRelationPrefix::new::<crate::piop::spartan::Lambda100>(
            layout.clone(),
        )
        .unwrap();
        let witness = XorMulWitness::new(&layout, &pairs(10, 3)).unwrap();
        assert!(matches!(
            protocol::prove_piop(&mut Blake3Transcript::new(), &prefix, &witness, &[0; 32]),
            Err(ProtocolError::UnsupportedLookup)
        ));
    }
}
