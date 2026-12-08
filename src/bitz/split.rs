//! Row weights in two halves, for a modulus wider than one fold carries.
//!
//! A fold `η_j = Σ_i w_i f_ij` must stay below the generator's order
//! `2^128 − 1`, so with `2^t` rows and residues `w_i < q` the scheme needs
//! `(q − 1)(2^t + 1) < 2^128 − 1`. A wider `q` writes every row weight as
//! `w_i = w_i^0 + 2^64·w_i^1` with both halves below `2^64` and folds the
//! halves separately: `Σ_j v_j η_j = Σ_j v_j (η_j^0 + 2^64·η_j^1)`.
//!
//! The halves are folded by the unchanged scheme over the block-diagonal
//! grid `h'` of twice the rows and twice the columns: row `i + l·2^t`
//! carries half `l` of `w_i`, column `j + l·2^s` the column weight
//! `v_j·2^{64 l}`, and `h'(i + l·2^t, j + l·2^s) = h(i, j)` with the
//! off-diagonal blocks zero. Column `j + l·2^s` then folds exactly
//! `η_j^l`, every fold below `2^{t+1}·2^64`, and the reconstruction is the
//! scheme's own. The grid `h'` is a map of `h` ([`SplitMap`] for a virtual
//! claim, [`super::chained`]'s split statement for a structured one), so the
//! GKR's claim on it transposes onto the committed bits as before, one
//! diagonal block at a time.

use circuit::linear_map::binary::VirtualMap;
use crypto_bigint::{NonZero, U128};

use super::params::{BitZParams, ClaimError, LinearClaim, ParamsError, Shape, ShapeError};
use field::Gf128 as Gf;

/// The width of a half: row weights below `2^64`.
pub const SPLIT_BITS: u32 = 64;

/// The block-diagonal grid of `shape`: one more row and one more column
/// variable (the half index, the top bit of each).
pub fn split_shape(shape: &Shape) -> Result<Shape, ShapeError> {
    Shape::new(shape.log_rows() + 1, shape.log_columns() + 1)
}

/// The parameters of `shape`'s split claim: the block-diagonal grid, the
/// modulus `q`, row weights below `2^64`.
pub fn split_params(shape: &Shape, q: u128, generator: Gf) -> Result<BitZParams, ParamsError> {
    let doubled = split_shape(shape).map_err(|_| ParamsError::FoldBoundExceeded)?;
    BitZParams::with_row_bound(doubled, q, generator, 1u128 << SPLIT_BITS)
}

/// `a·b mod q` for `a, b < 2^128`.
fn mul_mod(a: u128, b: u128, q: u128) -> u128 {
    let modulus = NonZero::<U128>::new_unwrap(U128::from_u128(q));
    let product = U128::from_u128(a).widening_mul(&U128::from_u128(b));
    u128::from(U128::rem_wide_vartime(product, &modulus))
}

/// The split claim on [`split_params`]'s grid for the claim
/// `Σ_{i,j} rows[i]·cols[j]·h(i, j) ≡ target (mod q)` on `2^t × 2^s`:
/// rows `[w mod 2^64 ; w ≫ 64]`, columns `[v ; v·2^64 mod q]`.
pub fn split_claim(
    params: &BitZParams,
    rows: &[u128],
    cols: &[u128],
    target: u128,
) -> Result<LinearClaim, ClaimError> {
    let q = params.q();
    if rows.iter().any(|&w| w >= q) {
        return Err(ClaimError::RowWeightOutOfRange);
    }
    if cols.iter().any(|&v| v >= q) {
        return Err(ClaimError::ColumnWeightOutOfRange);
    }
    let mask = (1u128 << SPLIT_BITS) - 1;
    let split_rows: Vec<u128> = rows
        .iter()
        .map(|&w| w & mask)
        .chain(rows.iter().map(|&w| w >> SPLIT_BITS))
        .collect();
    let shift = mul_mod(1u128 << 63, 2, q);
    let split_cols: Vec<u128> = cols
        .iter()
        .copied()
        .chain(cols.iter().map(|&v| mul_mod(v, shift, q)))
        .collect();
    LinearClaim::new(params, split_rows, split_cols, target)
}

/// The block-diagonal grid's per-column bit rows from `h`'s (`2^t` rows,
/// 64 bits per word): column `j` is `[h_j ; 0]`, column `j + 2^s` is
/// `[0 ; h_j]`.
pub fn split_rows(rows: &[Vec<u64>]) -> Vec<Vec<u64>> {
    let words = rows.first().map_or(0, Vec::len);
    let zeros = vec![0u64; words];
    let low = rows.iter().map(|row| {
        let mut column = row.clone();
        column.extend_from_slice(&zeros);
        column
    });
    let high = rows.iter().map(|row| {
        let mut column = zeros.clone();
        column.extend_from_slice(row);
        column
    });
    low.chain(high).collect()
}

/// The block-diagonal map of a virtual map `inner` onto a `2^t × 2^s`
/// claim grid: derived cell `d = j·2^t + i` of `inner` is cell
/// `j·2^{t+1} + i` (half 0) and cell `(j + 2^s)·2^{t+1} + 2^t + i`
/// (half 1) of the split grid.
pub struct SplitMap<'a, M: VirtualMap> {
    inner: &'a M,
    log_rows: usize,
    log_columns: usize,
    digest: [u8; 32],
}

impl<'a, M: VirtualMap> SplitMap<'a, M> {
    pub fn new(inner: &'a M, shape: &Shape) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"bitz/split-map/v1");
        hasher.update(&inner.digest());
        hasher.update(&(shape.log_rows() as u64).to_le_bytes());
        hasher.update(&(shape.log_columns() as u64).to_le_bytes());
        Self {
            inner,
            log_rows: shape.log_rows(),
            log_columns: shape.log_columns(),
            digest: *hasher.finalize().as_bytes(),
        }
    }

    fn half(&self, d: usize, half: usize) -> usize {
        let t = self.log_rows;
        let (j, i) = (d >> t, d & ((1usize << t) - 1));
        ((j + (half << self.log_columns)) << (t + 1)) + (half << t) + i
    }
}

/// The inner map's derived rows for one source column, mapped into half 0
/// and then half 1 (each increasing, half 0 below half 1).
pub struct SplitRows<'a, M: VirtualMap + 'a> {
    map: &'a SplitMap<'a, M>,
    first: M::ColumnRows<'a>,
    second: M::ColumnRows<'a>,
}

impl<'a, M: VirtualMap + 'a> Iterator for SplitRows<'a, M> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if let Some(d) = self.first.next() {
            return Some(self.map.half(d, 0));
        }
        self.second.next().map(|d| self.map.half(d, 1))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.first.len() + self.second.len();
        (n, Some(n))
    }
}

impl<'a, M: VirtualMap + 'a> ExactSizeIterator for SplitRows<'a, M> {}

impl<'a, M: VirtualMap> VirtualMap for SplitMap<'a, M> {
    type ColumnRows<'b>
        = SplitRows<'b, M>
    where
        Self: 'b;

    fn rows(&self) -> usize {
        1usize << (self.log_rows + self.log_columns + 2)
    }

    fn cols(&self) -> usize {
        self.inner.cols()
    }

    fn nnz(&self) -> usize {
        2 * self.inner.nnz()
    }

    fn digest(&self) -> [u8; 32] {
        self.digest
    }

    fn is_identity(&self) -> bool {
        false
    }

    fn column_rows(&self, column: usize) -> Option<Self::ColumnRows<'_>> {
        Some(SplitRows {
            map: self,
            first: self.inner.column_rows(column)?,
            second: self.inner.column_rows(column)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitz::fold::{fold_columns, reconstruct};

    struct Xorshift(u64);
    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn wide(&mut self) -> u128 {
            (u128::from(self.next()) << 64) | u128::from(self.next())
        }
    }

    /// The split claim's folds reconstruct the original claim's value, for
    /// a 126-bit modulus no single fold could carry at this height.
    #[test]
    fn split_folds_reconstruct_the_wide_claim() {
        let shape = Shape::new(10, 3).unwrap();
        let generator = crate::pcs::smallest_generator().into();
        let mut q = (1u128 << 126) - 137;
        while !field::is_probable_prime_public(&field::Uint::from(q)) {
            q -= 2;
        }
        assert!(BitZParams::new(shape, q, generator).is_err(), "q is wider than one fold");
        let params = split_params(&shape, q, generator).unwrap();
        let mut rng = Xorshift(0x5EED_5EED);
        let rows: Vec<u128> = (0..shape.rows()).map(|_| rng.wide() % q).collect();
        let cols: Vec<u128> = (0..shape.columns()).map(|_| rng.wide() % q).collect();
        let bits: Vec<Vec<u64>> = (0..shape.columns())
            .map(|_| (0..shape.rows() / 64).map(|_| rng.next()).collect())
            .collect();
        // The value of the original claim on `bits`.
        let mut target = 0u128;
        for (j, column) in bits.iter().enumerate() {
            for i in 0..shape.rows() {
                if column[i / 64] >> (i % 64) & 1 == 1 {
                    target = (target + mul_mod(rows[i], cols[j], q)) % q;
                }
            }
        }
        let claim = split_claim(&params, &rows, &cols, target).unwrap();
        let split = split_rows(&bits);
        let folds = fold_columns(params.shape(), &split, claim.row_exponents());
        assert!(folds.iter().all(|&fold| fold <= params.fold_bound()));
        assert_eq!(reconstruct(&claim, &folds, q), target);
    }

    /// The split map sends each inner row to its two diagonal cells, in
    /// increasing order, and binds the inner digest.
    #[test]
    fn split_map_places_both_halves() {
        use circuit::linear_map::{CscMatrix, binary::PreparedVirtualMap};
        let shape = Shape::new(7, 2).unwrap();
        let cells = 1usize << shape.log_bits();
        let mut rng = Xorshift(77);
        // 40 source columns, each touching up to three derived cells.
        let mut offsets = vec![0usize];
        let mut indices = Vec::new();
        for _ in 0..40 {
            let mut rows: Vec<usize> = (0..3).map(|_| (rng.next() as usize) % cells).collect();
            rows.sort_unstable();
            rows.dedup();
            indices.extend(rows);
            offsets.push(indices.len());
        }
        let matrix = CscMatrix::try_from_binary_csc(cells, offsets, indices).expect("csc");
        let inner = PreparedVirtualMap::from_implicit(matrix).expect("map");
        let map = SplitMap::new(&inner, &shape);
        assert_eq!(map.nnz(), 2 * inner.nnz());
        assert_ne!(map.digest(), inner.digest());
        let t = shape.log_rows();
        for c in 0..inner.cols() {
            let rows: Vec<usize> = inner.column_rows(c).map(|r| r.collect()).unwrap_or_default();
            let split: Vec<usize> = map.column_rows(c).map(|r| r.collect()).unwrap_or_default();
            assert_eq!(split.len(), 2 * rows.len());
            assert!(split.windows(2).all(|w| w[0] < w[1]));
            for (k, &d) in rows.iter().enumerate() {
                let (j, i) = (d >> t, d & ((1 << t) - 1));
                assert_eq!(split[k], (j << (t + 1)) + i);
                assert_eq!(split[rows.len() + k], ((j + shape.columns()) << (t + 1)) + (1 << t) + i);
            }
        }
    }
}
