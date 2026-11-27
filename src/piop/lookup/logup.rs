//! LogUp-GKR membership lookups, proved modulo the runtime prime.
//!
//! **Relation (over the integers).** `k` witness columns `f_0, …, f_{k−1}`,
//! each of `2^n` non-negative integers, and a public table `T` of `2^m`
//! non-negative integers: every `f_i(x)` is an entry of `T`.
//!
//! **Proof (over `F_q`).** With integer multiplicities `μ(t)` (how often
//! `T(t)` is looked up), the relation implies
//!
//! ```text
//!   Σ_{i, x} 1 / (β − f_i(x))  =  Σ_t μ(t) / (β − T(t))          (*)
//! ```
//!
//! as rational functions of `β`. Two fractional-sum GKRs prove the two sides
//! at a transcript-drawn `β` and the verifier compares the roots.
//!
//! **Soundness.** Suppose some `f_i(x) = v` is not in `T`. All values lie in
//! `[0, 2^B)` with `2^B < q`, so `v` differs from every table entry modulo
//! `q`, and the left side of (*) has a pole at `v` with residue
//! `#{(i, x) : f_i(x) = v} mod q`, nonzero because the count is below `q`.
//! The right side has no pole there, so (*) fails as an identity, and a
//! random `β` satisfies it with probability at most `(k·2^n + 2^m) / q`
//! (the degree after clearing denominators). That term is what
//! [`beta_grinding_bits`] covers with proof of work when `q` is too small
//! for the target. Multiplicities must be below `q`; they are integers at
//! most `k·2^n`.
//!
//! **Claims left.** The witness side leaves the column evaluations
//! `f̃_i(ρ_x)` at one shared point (the caller turns them into evaluations of
//! its committed assignment). The table side leaves `μ̃(ρ_t)` (the caller
//! opens it against the multiplicity commitment it bound before `β`) and
//! `T̃(ρ_t)`, which the verifier evaluates itself.
//!
//! **Witness tree layout.** Leaf `x + 2^n i` is `(1, β − f_i(x))` for
//! `i < k`; the `2^κ − k` padding columns (`κ = ⌈log₂ k⌉`) are `(0, 1)`. The
//! leaf point is `(ρ_x, ρ_i)`, low coordinates first.

use field::{BatchMulAcc, RingOps};

use crate::{
    piop::spartan::{
        SpartanField, absorb_field_elements, absorb_spartan_message,
        protocol::{check_boundary, grind_boundary},
        squeeze_field,
    },
    sumcheck::proof::validate_field_elements,
    transcript::traits::Transcript,
};

use super::{
    LookupError,
    gkr::{FractionalGkrProof, accumulate, eq_table, prove_fractional_sum, verify_fractional_sum},
    table::LookupTable,
};

const STATEMENT_TAG: &[u8] = b"bitz/lookup/logup-gkr/statement/v1";
const COLUMNS_TAG: &[u8] = b"bitz/lookup/logup-gkr/column-evaluations/v1";
/// Grinding domain of the `β` draw.
pub const BETA_GRINDING_DOMAIN: &[u8] = b"bitz/lookup/logup-gkr/beta-grinding/v1";

/// The public shape of a lookup: `num_columns` columns of `2^column_vars`
/// values, each below `2^value_bits`, looked up in `table`.
#[derive(Clone, Copy, Debug)]
pub struct LookupStatement<'t, T> {
    pub table: &'t T,
    pub num_columns: usize,
    pub column_vars: usize,
    /// Every column value is below `2^value_bits` by construction (the
    /// caller's commitment bounds it).
    pub value_bits: u32,
    /// Proof-of-work bits on the `β` draw ([`beta_grinding_bits`]).
    pub beta_grinding_bits: u32,
}

impl<T: LookupTable> LookupStatement<'_, T> {
    /// `⌈log₂ num_columns⌉`.
    pub fn column_index_vars(&self) -> usize {
        self.num_columns.next_power_of_two().trailing_zeros() as usize
    }

    /// Variables of the witness fraction tree.
    pub fn witness_depth(&self) -> usize {
        self.column_vars + self.column_index_vars()
    }

    /// The number of looked-up values, `k · 2^n`.
    pub fn lookups(&self) -> usize {
        self.num_columns << self.column_vars
    }

    fn validate(&self, modulus_bits: usize) -> Result<(), LookupError> {
        if self.num_columns == 0 || self.witness_depth() == 0 || self.table.log_len() == 0 {
            return Err(LookupError::InvalidShape);
        }
        // Integer soundness: two values below 2^B < q are congruent mod q
        // only when equal. q ≥ 2^(modulus_bits − 1).
        let bound = self.value_bits.max(self.table.value_bits()) as usize;
        if bound + 1 > modulus_bits {
            return Err(LookupError::ValuesTooWide {
                value_bits: bound as u32,
                modulus_bits,
            });
        }
        Ok(())
    }

    fn absorb(&self, transcript: &mut impl Transcript) {
        let mut payload = Vec::new();
        for value in [
            self.num_columns as u64,
            self.column_vars as u64,
            self.table.log_len() as u64,
            u64::from(self.value_bits),
            u64::from(self.beta_grinding_bits),
        ] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        payload.extend_from_slice(&self.table.label());
        absorb_spartan_message(transcript, STATEMENT_TAG, &payload);
    }
}

/// Proof-of-work bits that bring the `β` term `(lookups + table_len) / q`
/// down to `2^-lambda`, for a prime of `modulus_bits` bits
/// (`q ≥ 2^(modulus_bits − 1)`).
pub fn beta_grinding_bits(
    lambda: u32,
    lookups: usize,
    table_len: usize,
    modulus_bits: usize,
) -> u32 {
    let degree = lookups.saturating_add(table_len).max(1);
    let degree_bits = usize::BITS - (degree - 1).leading_zeros(); // ⌈log₂⌉
    let available = modulus_bits.saturating_sub(1) as u32;
    (lambda + degree_bits).saturating_sub(available)
}

/// Integer multiplicities `μ(t)` of the columns in `table`.
pub fn multiplicities<T: LookupTable>(
    table: &T,
    columns: &[Vec<u128>],
) -> Result<Vec<u64>, LookupError> {
    let mut counts = vec![0u64; 1usize << table.log_len()];
    for (column, values) in columns.iter().enumerate() {
        for (row, value) in values.iter().enumerate() {
            let index = table
                .index_of(*value)
                .ok_or(LookupError::ValueNotInTable { column, row })?;
            counts[index] += 1;
        }
    }
    Ok(counts)
}

/// A LogUp-GKR proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogupProof<F> {
    pub beta_nonce: u64,
    pub witness: FractionalGkrProof<F>,
    pub column_evaluations: Vec<F>,
    pub table: FractionalGkrProof<F>,
}

impl<F> LogupProof<F> {
    /// Field elements carried (excluding the nonce).
    pub fn payload_elements(&self) -> usize {
        self.witness.payload_elements()
            + self.column_evaluations.len()
            + self.table.payload_elements()
    }
}

/// The evaluation claims a lookup leaves for the caller's commitments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupClaims<F> {
    /// `column_vars` coordinates, low first.
    pub column_point: Vec<F>,
    /// `f̃_i(column_point)` for every column.
    pub column_evaluations: Vec<F>,
    /// `log_len` coordinates, low first.
    pub multiplicity_point: Vec<F>,
    /// `μ̃(multiplicity_point)`.
    pub multiplicity_evaluation: F,
}

/// Proves that every column value lies in the table. The caller has already
/// bound the multiplicity commitment; this draws `β` after it.
pub fn prove_logup<F: SpartanField, T: LookupTable>(
    transcript: &mut impl Transcript,
    statement: &LookupStatement<'_, T>,
    columns: &[Vec<u128>],
    multiplicities: &[u64],
    cfg: &F::Config,
) -> Result<(LogupProof<F>, LookupClaims<F>), LookupError> {
    let modulus_bits = modulus_bits::<F>(cfg);
    statement.validate(modulus_bits)?;
    let n = statement.column_vars;
    if columns.len() != statement.num_columns
        || columns.iter().any(|c| c.len() != 1usize << n)
        || multiplicities.len() != 1usize << statement.table.log_len()
    {
        return Err(LookupError::InvalidShape);
    }
    statement.absorb(transcript);
    let beta_nonce = grind_boundary(
        transcript,
        BETA_GRINDING_DOMAIN,
        statement.beta_grinding_bits,
    )?;
    let beta: F = squeeze_field(transcript, cfg)?;

    // Witness side.
    let witness_scope = tracing::info_span!("lookup:witness_gkr").entered();
    let leaves = 1usize << statement.witness_depth();
    let real = statement.lookups();
    let numerators: Vec<F> = (0..leaves)
        .map(|leaf| if leaf < real { cfg.one() } else { cfg.zero() })
        .collect();
    let leaf_denominator = |leaf: usize| -> F {
        if leaf < real {
            cfg.sub(&beta, &F::from_with_cfg(columns[leaf >> n][leaf & ((1 << n) - 1)], cfg))
        } else {
            cfg.one()
        }
    };
    #[cfg(feature = "parallel")]
    let denominators: Vec<F> = {
        use rayon::prelude::*;
        (0..leaves).into_par_iter().map(leaf_denominator).collect()
    };
    #[cfg(not(feature = "parallel"))]
    let denominators: Vec<F> = (0..leaves).map(leaf_denominator).collect();
    let (witness, witness_leaf) =
        prove_fractional_sum(transcript, numerators, denominators, cfg)?;
    let column_scope = tracing::info_span!("lookup:column_evaluations").entered();
    let column_point = witness_leaf.point[..n].to_vec();
    let column_eq = eq_table(&column_point, cfg);
    let column_evaluations: Vec<F> = columns
        .iter()
        .map(|column| {
            let [sum] = accumulate::<F, 1>(column.len(), cfg, |acc, x| {
                if column[x] != 0 {
                    cfg.mul_acc(&mut acc[0], &column_eq[x], &F::from_with_cfg(column[x], cfg));
                }
            });
            sum
        })
        .collect();
    drop(column_scope);
    absorb_spartan_message(transcript, COLUMNS_TAG, &[]);
    absorb_field_elements(transcript, &column_evaluations, cfg);
    drop(witness_scope);

    // Table side.
    let _table_scope = tracing::info_span!("lookup:table_gkr").entered();
    let table_len = 1usize << statement.table.log_len();
    let numerators: Vec<F> = multiplicities
        .iter()
        .map(|m| F::from_with_cfg(*m, cfg))
        .collect();
    let denominators: Vec<F> = (0..table_len)
        .map(|t| cfg.sub(&beta, &F::from_with_cfg(statement.table.value(t), cfg)))
        .collect();
    let (table, table_leaf) = prove_fractional_sum(transcript, numerators, denominators, cfg)?;

    Ok((
        LogupProof {
            beta_nonce,
            witness,
            column_evaluations: column_evaluations.clone(),
            table,
        },
        LookupClaims {
            column_point,
            column_evaluations,
            multiplicity_point: table_leaf.point,
            multiplicity_evaluation: table_leaf.numerator,
        },
    ))
}

/// Verifies a [`prove_logup`] proof, returning the claims the caller must
/// discharge against its commitments.
pub fn verify_logup<F: SpartanField, T: LookupTable>(
    transcript: &mut impl Transcript,
    statement: &LookupStatement<'_, T>,
    proof: &LogupProof<F>,
    cfg: &F::Config,
) -> Result<LookupClaims<F>, LookupError> {
    let modulus_bits = modulus_bits::<F>(cfg);
    statement.validate(modulus_bits)?;
    if proof.column_evaluations.len() != statement.num_columns {
        return Err(LookupError::InvalidShape);
    }
    validate_field_elements(&proof.column_evaluations, cfg)?;
    statement.absorb(transcript);
    check_boundary(
        transcript,
        BETA_GRINDING_DOMAIN,
        statement.beta_grinding_bits,
        proof.beta_nonce,
    )?;
    let beta: F = squeeze_field(transcript, cfg)?;

    // Witness side: the leaf claim against the sent column evaluations.
    let n = statement.column_vars;
    let witness_leaf =
        verify_fractional_sum(transcript, &proof.witness, statement.witness_depth(), cfg)?;
    let (column_point, index_point) = witness_leaf.point.split_at(n);
    let index_eq = eq_table(index_point, cfg);
    let real = index_eq[..statement.num_columns]
        .iter()
        .fold(cfg.zero(), |acc, e| cfg.add(&acc, e));
    let weighted = index_eq
        .iter()
        .zip(&proof.column_evaluations)
        .fold(cfg.zero(), |acc, (e, f)| cfg.add(&acc, &cfg.mul(e, f)));
    // q̃ = Σ_{i<k} e_i (β − f_i) + Σ_{i≥k} e_i  =  β·real − weighted + 1 − real.
    let expected_denominator = cfg.add(
        &cfg.sub(&cfg.mul(&beta, &real), &weighted),
        &cfg.sub(&cfg.one(), &real),
    );
    if witness_leaf.numerator != real || witness_leaf.denominator != expected_denominator {
        return Err(LookupError::LeafMismatch);
    }
    absorb_spartan_message(transcript, COLUMNS_TAG, &[]);
    absorb_field_elements(transcript, &proof.column_evaluations, cfg);

    // Table side: the denominator MLE is β − T̃.
    let table_leaf = verify_fractional_sum(
        transcript,
        &proof.table,
        statement.table.log_len(),
        cfg,
    )?;
    let table_eval = statement.table.evaluate_mle(&table_leaf.point, cfg);
    if table_leaf.denominator != cfg.sub(&beta, &table_eval) {
        return Err(LookupError::LeafMismatch);
    }

    // The two sides agree as fractions with nonzero denominators.
    let [pw, qw] = proof.witness.root;
    let [pt, qt] = proof.table.root;
    if F::is_zero(&qw) || F::is_zero(&qt) {
        return Err(LookupError::ZeroDenominator);
    }
    if cfg.mul(&pw, &qt) != cfg.mul(&pt, &qw) {
        return Err(LookupError::RootMismatch);
    }

    Ok(LookupClaims {
        column_point: column_point.to_vec(),
        column_evaluations: proof.column_evaluations.clone(),
        multiplicity_point: table_leaf.point,
        multiplicity_evaluation: table_leaf.numerator,
    })
}

fn modulus_bits<F: SpartanField>(cfg: &F::Config) -> usize {
    // The canonical modulus encoding is little-endian.
    let encoding = F::canonical_modulus_encoding(cfg);
    encoding
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |i| 8 * i + 8 - encoding[i].leading_zeros() as usize)
}
