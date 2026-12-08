//! Joint opening of two committed binary witnesses.
//!
//! Two witnesses committed at different times (with the same Reed–Solomon
//! code and position count, see [`Geometry`]) are opened together: each one's
//! claim is a factored bit functional ([`BinaryClaim`]), one degree-2
//! sumcheck over their virtual concatenation reduces both to one evaluation
//! of the virtual witness ([`sumcheck`]), and one ring switch plus one
//! Ligerito continuation opens that against both Merkle roots ([`opening`]).
//! The hybrid composition (`crate::hybrid`) and the protocol's lookups both
//! use it.

pub(crate) mod geometry;
pub(crate) mod opening;
pub(crate) mod sumcheck;

pub(crate) use geometry::Geometry;

use crate::poly::univariate::binary_gf128::Gf128 as Gf;
use flock_core::field::Gf128;

/// A factored claim on a committed bit witness:
/// `Σ_{i, j} high_eq[i] · low[j] · bit_j(word i)` over the witness's packed
/// words read as `low.len()`-bit rows, `= value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BinaryClaim {
    pub low: Vec<Gf128>,
    pub high_point: Vec<Gf128>,
    pub value: Gf128,
}

/// A joint opening the verifier rejects, or a geometry it cannot take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
}
