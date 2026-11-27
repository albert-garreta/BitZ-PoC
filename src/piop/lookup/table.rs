//! Public lookup tables over the integers.
//!
//! A table is a list of `2^log_len` non-negative integers below
//! `2^value_bits`, indexed low-coordinate-first. The verifier never reads a
//! table entry by entry: it evaluates the table's multilinear extension at
//! the point the table-side GKR leaves, so a table either has a closed-form
//! MLE ([`RangeTable`], [`XorTable`]) or is small enough to evaluate densely
//! ([`ExplicitTable`]).
//!
//! Tuples are looked up as one integer: a relation encodes `(a, b, c)` as
//! `a + 2^{w_a} b + 2^{w_a + w_b} c`. The encoding is injective over the
//! integers because each component is bounded by its committed bit width,
//! and it stays injective modulo the runtime prime because every encoded
//! value is far below it. No random fingerprint is needed.

use std::collections::HashMap;

use field::RingOps;

use crate::piop::spartan::SpartanField;

use super::gkr::evaluate_mle;

/// A public table the lookup argument can check membership in.
pub trait LookupTable: Sync {
    /// `log₂` of the number of entries.
    fn log_len(&self) -> usize;

    /// Every entry is below `2^value_bits`.
    fn value_bits(&self) -> u32;

    /// Entry `index` (low-coordinate-first index).
    fn value(&self, index: usize) -> u128;

    /// The index of `value` in the table, if present (the first one when a
    /// table repeats a value).
    fn index_of(&self, value: u128) -> Option<usize>;

    /// The table's multilinear extension at `point` (`log_len` coordinates,
    /// low first), reduced modulo the field's prime.
    fn evaluate_mle<F: SpartanField>(&self, point: &[F], cfg: &F::Config) -> F;

    /// Bytes that identify the table in a transcript.
    fn label(&self) -> Vec<u8>;
}

/// `2^k` as a field element (`k < 128`).
fn pow2<F: SpartanField>(k: u32, cfg: &F::Config) -> F {
    F::from_with_cfg(1u128 << k, cfg)
}

/// `Σ_j 2^{shift + j} x_j` over a run of coordinates.
fn weighted_bits<F: SpartanField>(coordinates: &[F], shift: u32, cfg: &F::Config) -> F {
    coordinates
        .iter()
        .enumerate()
        .fold(cfg.zero(), |acc, (j, x)| {
            cfg.add(&acc, &cfg.mul(&pow2::<F>(shift + j as u32, cfg), x))
        })
}

/// The range table `T[i] = i` for `i < 2^bits`: membership is the range
/// check `0 ≤ v < 2^bits`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RangeTable {
    pub bits: u32,
}

impl LookupTable for RangeTable {
    fn log_len(&self) -> usize {
        self.bits as usize
    }

    fn value_bits(&self) -> u32 {
        self.bits
    }

    fn value(&self, index: usize) -> u128 {
        index as u128
    }

    fn index_of(&self, value: u128) -> Option<usize> {
        (value < (1u128 << self.bits)).then_some(value as usize)
    }

    fn evaluate_mle<F: SpartanField>(&self, point: &[F], cfg: &F::Config) -> F {
        weighted_bits(point, 0, cfg)
    }

    fn label(&self) -> Vec<u8> {
        let mut label = b"bitz/lookup/table/range/v1".to_vec();
        label.extend_from_slice(&self.bits.to_le_bytes());
        label
    }
}

/// The `w`-bit XOR table: entry `a + 2^w b` is `a + 2^w b + 2^{2w} (a ⊕ b)`
/// for `a, b < 2^w`. Its MLE is closed-form because bit `j` of `a ⊕ b` is
/// the multilinear `a_j + b_j − 2 a_j b_j`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XorTable {
    pub bits: u32,
}

impl XorTable {
    /// The encoded triple `(a, b, a ⊕ b)`.
    pub fn encode(&self, a: u128, b: u128) -> u128 {
        let w = self.bits;
        a | (b << w) | ((a ^ b) << (2 * w))
    }
}

impl LookupTable for XorTable {
    fn log_len(&self) -> usize {
        2 * self.bits as usize
    }

    fn value_bits(&self) -> u32 {
        3 * self.bits
    }

    fn value(&self, index: usize) -> u128 {
        let mask = (1usize << self.bits) - 1;
        self.encode((index & mask) as u128, (index >> self.bits) as u128)
    }

    fn index_of(&self, value: u128) -> Option<usize> {
        let w = self.bits;
        let mask = (1u128 << w) - 1;
        let (a, b, c) = (value & mask, (value >> w) & mask, value >> (2 * w));
        (c == (a ^ b)).then_some((a | (b << w)) as usize)
    }

    fn evaluate_mle<F: SpartanField>(&self, point: &[F], cfg: &F::Config) -> F {
        let w = self.bits as usize;
        let (a, b) = point.split_at(w);
        let two = F::from_with_cfg(2u64, cfg);
        let xor_bits: Vec<F> = a
            .iter()
            .zip(b)
            .map(|(x, y)| cfg.sub(&cfg.add(x, y), &cfg.mul(&two, &cfg.mul(x, y))))
            .collect();
        let shift = self.bits;
        cfg.add(
            &cfg.add(&weighted_bits(a, 0, cfg), &weighted_bits(b, shift, cfg)),
            &weighted_bits(&xor_bits, 2 * shift, cfg),
        )
    }

    fn label(&self) -> Vec<u8> {
        let mut label = b"bitz/lookup/table/xor/v1".to_vec();
        label.extend_from_slice(&self.bits.to_le_bytes());
        label
    }
}

/// An arbitrary table listed entry by entry (power-of-two length). The
/// verifier evaluates its MLE densely, so this suits small tables.
#[derive(Clone, Debug)]
pub struct ExplicitTable {
    values: Vec<u128>,
    value_bits: u32,
    index: HashMap<u128, usize>,
}

impl ExplicitTable {
    /// `None` unless the length is a power of two (at least 2).
    pub fn new(values: Vec<u128>) -> Option<Self> {
        if values.len() < 2 || !values.len().is_power_of_two() {
            return None;
        }
        let max = values.iter().copied().max().unwrap_or(0);
        let value_bits = 128 - max.leading_zeros();
        let mut index = HashMap::with_capacity(values.len());
        for (i, value) in values.iter().enumerate() {
            index.entry(*value).or_insert(i);
        }
        Some(Self {
            values,
            value_bits,
            index,
        })
    }
}

impl LookupTable for ExplicitTable {
    fn log_len(&self) -> usize {
        self.values.len().trailing_zeros() as usize
    }

    fn value_bits(&self) -> u32 {
        self.value_bits
    }

    fn value(&self, index: usize) -> u128 {
        self.values[index]
    }

    fn index_of(&self, value: u128) -> Option<usize> {
        self.index.get(&value).copied()
    }

    fn evaluate_mle<F: SpartanField>(&self, point: &[F], cfg: &F::Config) -> F {
        let values: Vec<F> = self
            .values
            .iter()
            .map(|v| F::from_with_cfg(*v, cfg))
            .collect();
        evaluate_mle(&values, point, cfg)
    }

    fn label(&self) -> Vec<u8> {
        let mut label = b"bitz/lookup/table/explicit/v1".to_vec();
        label.extend_from_slice(&(self.values.len() as u64).to_le_bytes());
        let digest = blake3::hash(
            &self
                .values
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<u8>>(),
        );
        label.extend_from_slice(digest.as_bytes());
        label
    }
}
