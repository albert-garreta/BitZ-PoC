//! The joint bit sumcheck, shared with the protocol's lookups: see
//! [`crate::joint::sumcheck`].
pub(crate) use crate::joint::sumcheck::{Proof, Scratch, encode, eq_table, inputs, verify};
// The kernels that the Falcon sources' joint sumcheck and openings reuse.
#[allow(unused_imports)]
pub(crate) use crate::joint::sumcheck::{
    CompressedCodec, apply, bit_marginals, byte_table, dense_fold, fold, packed_round, table,
    take_cleared,
};
