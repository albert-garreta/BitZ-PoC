//! Witness lookups at the PIOP level.
//!
//! BitZ commits integers; a lookup relation is stated over the integers and
//! proved modulo the runtime prime `q` that the protocol draws after the
//! commitment. The argument is LogUp-GKR ([`logup`]): the only object it
//! commits is the multiplicity vector, which the caller commits after `q`
//! (as integers in `[0, q)`) and opens modulo `q`; the witness side leaves
//! evaluations of the looked-up columns, which the caller reduces to its
//! committed assignment.
//!
//! - [`gkr`]: the fractional-sum GKR both sides run.
//! - [`table`]: public tables with verifier-evaluable MLEs.
//! - [`logup`]: the lookup prover and verifier.

pub mod gkr;
pub mod logup;
pub mod table;

#[cfg(test)]
mod tests;

pub use logup::{
    LogupProof, LookupClaims, LookupStatement, beta_grinding_bits, multiplicities, prove_logup,
    verify_logup,
};
pub use table::{ExplicitTable, LookupTable, RangeTable, XorTable};

use thiserror::Error;

/// Failures of the lookup argument.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum LookupError {
    #[error("lookup inputs have an invalid shape")]
    InvalidShape,
    #[error("column {column}, row {row}: value is not in the table")]
    ValueNotInTable { column: usize, row: usize },
    #[error("lookup values of {value_bits} bits are not below a {modulus_bits}-bit prime")]
    ValuesTooWide { value_bits: u32, modulus_bits: usize },
    #[error("the field is too small for the interpolation constants")]
    FieldTooSmall,
    #[error("GKR layer {layer} is inconsistent")]
    LayerMismatch { layer: usize },
    #[error("a GKR leaf claim is inconsistent with the lookup statement")]
    LeafMismatch,
    #[error("a fraction-tree root has a zero denominator")]
    ZeroDenominator,
    #[error("the witness and table fraction sums differ")]
    RootMismatch,
    #[error(transparent)]
    Sumcheck(crate::sumcheck::SumcheckError),
    #[error(transparent)]
    Grinding(#[from] crate::piop::spartan::grinding::GrindingError),
}
