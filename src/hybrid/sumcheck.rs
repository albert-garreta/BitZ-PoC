//! The joint bit sumcheck, shared with the protocol's lookups: see
//! [`crate::joint::sumcheck`].
pub(crate) use crate::joint::sumcheck::{Proof, Scratch, encode, eq_table, inputs, verify};
