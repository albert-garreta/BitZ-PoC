//! A structured virtual opening for the SHA-256 chain + ECDSA map: the
//! same fold and GKR as [`super::virt`], but on grids laid out so that the
//! transposed weights `Mᵀ(u1 ⊗ u2)` are a short sum of tensors
//! ([`SumClaimGf`]) instead of one dense vector over every committed cell.
//!
//! The map (`chained_packed_source` + an identity `chained_packed_source_tail`)
//! has `n` instances of one local relation, a chain link from each instance's
//! cells into the next instance's rows, a distinguished last instance, one
//! shared constant source, and a tail relation whose first `aliases` source
//! columns alias existing cells (the constant and the last instance's digest)
//! while its other source columns are the tail's own committed cells; native
//! derived rows are local-major (`d = i + n·r`), native committed cells
//! instance-major with the non-power-of-two stride `SHA_F`.
//!
//! Both grids have `2^LOG_ROWS` rows and `2^s` columns ("blocks"):
//! * derived: a bit permutation of the native index `d` — the row is bits
//!   `k..k+LOG_ROWS` (the local row `r mod 2^LOG_ROWS`), the block the
//!   instance bits `0..k` plus the bits above (`r div 2^LOG_ROWS`, or the
//!   tail's high bits). The mod-q claim, an eq tensor over the bits of `d`,
//!   is a tensor over this split too, so the fold and GKR run unchanged;
//! * committed: two instances per block (`SHA_F ≤ 2^{LOG_ROWS-1}` cells each
//!   at rows `u·2^{LOG_ROWS-1} + c`), then the tail cells at the mirror of
//!   their derived position (the tail map is the identity, so tail source
//!   `σ` is derived row `σ`), the constant at the mirror of tail row 0.
//!
//! With that, every committed cell's weight is `(row factor)·(block factor)`
//! per map part and sub-block: the local relation, the chain link, the last
//! instance, the tail (`u1`, cut to the tail's real cells), the digest
//! aliases (one sparse row vector on the last instance's block) and the
//! constant — 15 to 17 tensors over the committed grid, each with a
//! `2^LOG_ROWS`-entry row vector the verifier derives from `u1` and the
//! local maps in `O(nnz)` and a block vector read off `u2`.

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use super::{
    BitZProver, BitZVerifier, ProveError, VerifyError,
    params::{BitZParams, LinearClaim, Root, Shape, SumClaimGf},
    pcs::{OpeningQuery, Pcs, StatementBinding},
    reduce,
    transcript::{ProverState, VerifierState},
};
use crate::ligerito_flock::FlockCommitHint;
use crate::pcs::IntegerMatrixLayout;
use circuit::linear_map::binary::{
    ChainedPackedSourceMap, ChainedPackedSourceParts, ChainedSourceTail, PreparedVirtualMap,
};
use field::Gf128 as Gf;
use spongefish::Encoding;

/// Rows of both grids: the largest the single-fold gate admits for a
/// 113-bit modulus, `(q − 1)(2^14 + 1) < 2^128 − 1` (`BitZParams::new`).
pub const LOG_ROWS: usize = 14;

const CHAINED_STATEMENT_LABEL: &[u8] = b"bitz/chained-virtual-statement/v1";

/// A map or claim the structured opening cannot take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainedError {
    /// The instance count is not a power of two of at least 8 (the block
    /// transposes read an instance row in whole bytes).
    Instances,
    /// The local relation fills two sub-blocks or more (the tail must start
    /// inside the second, where the prover's layout puts the constant), or
    /// has fewer rows than one block (then the tail would share blocks with
    /// the SHA rows).
    LocalRows,
    /// More nonconstant local cells than half a block.
    LocalCells,
    /// The tail map is not the identity, its offsets are not the chain's,
    /// its row 0 is not the shared constant, or another alias does not read
    /// a cell of the last instance's block.
    Tail,
    /// The chain link reads the constant, or the first instance's boundary
    /// map reads nonconstant cells: the tensors carry neither.
    Boundary,
    /// The native derived index width is too small for the grids.
    Width,
    /// The claim does not match the derived grid or has noncanonical residues.
    Claim,
    /// The reduced query is not the factored claim the GKR produces.
    UnsupportedQuery,
    /// The prover's or the scheme's parameters are not the statement's.
    ParameterMismatch,
}

/// The block geometry both roles derive from the map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainedGeometry {
    /// `k`: `log₂` of the instance count.
    pub log_instances: usize,
    /// `n`.
    pub instances: usize,
    /// Derived rows per instance (`SHA_H`).
    pub local_rows: usize,
    /// Nonconstant committed cells per instance (`SHA_F`); the local maps
    /// have `local_cells + 1` source columns, column 0 the shared constant.
    pub local_cells: usize,
    /// The tail relation's rows (= its source columns: identity).
    pub tail_rows: usize,
    /// Its aliased source prefix (`P_INPUT_ALIAS`).
    pub aliases: usize,
    /// Native derived index of tail row 0: `local_rows · instances`.
    pub h_offset: usize,
    /// Native committed index of tail cell 0: `1 + local_cells · instances`.
    pub f_offset: usize,
    /// Width of the native derived index: every derived cell is below
    /// `2^native_bits`, and both grids have `2^native_bits` cells.
    pub native_bits: usize,
    /// Committed blocks holding the instances, `2^{extra_rows + 1}` per block.
    pub sha_blocks: usize,
    /// `e`: the instance's top bits moved into the row index, so both grids
    /// have `2^{LOG_ROWS + e}` rows ([`ChainedGeometry::with_extra_rows`]).
    pub extra_rows: usize,
}

impl ChainedGeometry {
    pub fn new(
        parts: &ChainedPackedSourceParts<'_>,
        tail: &ChainedSourceTail<'_>,
        native_bits: usize,
    ) -> Result<Self, ChainedError> {
        let instances = parts.instances;
        // The block transposes read an instance row in whole bytes.
        if !instances.is_power_of_two() || instances < 8 {
            return Err(ChainedError::Instances);
        }
        let log_instances = instances.ilog2() as usize;
        let local_rows = parts.local.rows();
        if local_rows >= 2 << LOG_ROWS || local_rows < 1 << LOG_ROWS {
            return Err(ChainedError::LocalRows);
        }
        let local_cells = parts.local.cols().saturating_sub(1);
        if local_cells == 0 || local_cells > 1 << (LOG_ROWS - 1) {
            return Err(ChainedError::LocalCells);
        }
        for map in [parts.prev, parts.first, parts.last] {
            if map.rows() != local_rows || map.cols() != local_cells + 1 {
                return Err(ChainedError::LocalRows);
            }
        }
        // The tensors carry `first` through its constant column only and no
        // constant read of the chain link (which `ChainedPackedSourceMap::new`
        // refuses too): other maps are not eligible for this opening.
        if parts
            .prev
            .matrix()
            .column(0)
            .is_none_or(|column| !column.is_empty())
            || ChainedPackedSourceMap::nonconstant_column_span(parts.first) != (0, 0)
        {
            return Err(ChainedError::Boundary);
        }
        let h_offset = local_rows * instances;
        let f_offset = 1 + local_cells * instances;
        let aliases = tail.aliases.len();
        // The digest aliases are nonconstant cells of the last instance's
        // block (their tensor has that one block).
        let on_last_block = |source: usize| {
            source != 0
                && source < f_offset
                && ((source - 1) / local_cells) >> 1 == (instances - 1) >> 1
        };
        if !tail.map.is_identity()
            || tail.map.rows() != tail.map.cols()
            || tail.row_offset != h_offset
            || tail.source_offset != f_offset
            || aliases == 0
            // Tail row 0 is the shared constant.
            || tail.aliases[0] != 0
            || !tail.aliases[1..].iter().all(|&source| on_last_block(source))
            || aliases > tail.map.cols()
        {
            return Err(ChainedError::Tail);
        }
        let tail_rows = tail.map.rows();
        let cells = h_offset + tail_rows;
        if native_bits < log_instances + LOG_ROWS + 1 || cells > 1usize << native_bits {
            return Err(ChainedError::Width);
        }
        Ok(Self {
            log_instances,
            instances,
            local_rows,
            local_cells,
            tail_rows,
            aliases,
            h_offset,
            f_offset,
            native_bits,
            sha_blocks: instances / 2,
            extra_rows: 0,
        })
    }

    /// The same layout with the instance's top `extra` bits moved into the
    /// row index: both grids get `2^{LOG_ROWS + extra}` rows (a narrower
    /// projection modulus, fewer column folds), a derived chunk spreads over
    /// `m = n / 2^extra` blocks and a committed block holds `2^{extra + 1}`
    /// instances. `m` must stay at least 8 (the transposes read whole bytes)
    /// and the digest aliases on the last instance's block.
    pub fn with_extra_rows(mut self, extra: usize, tail: &ChainedSourceTail<'_>) -> Result<Self, ChainedError> {
        if extra + 3 > self.log_instances {
            return Err(ChainedError::Instances);
        }
        self.extra_rows = extra;
        self.sha_blocks = self.instances >> (extra + 1);
        for &source in &tail.aliases[1..] {
            let (instance, cell) = ((source - 1) / self.local_cells, (source - 1) % self.local_cells);
            if self.committed_sha_position(instance, cell).1 != self.last_block() {
                return Err(ChainedError::Tail);
            }
        }
        Ok(self)
    }

    /// `log₂` of both grids' rows: `LOG_ROWS + extra_rows`.
    pub fn log_rows(&self) -> usize {
        LOG_ROWS + self.extra_rows
    }

    /// `m = n / 2^extra_rows`: the instances a derived chunk spreads over
    /// (their low `k − extra_rows` bits pick the block).
    pub fn chunk_instances(&self) -> usize {
        self.instances >> self.extra_rows
    }

    /// Both grids' shape.
    pub fn shape(&self) -> Result<Shape, super::params::ShapeError> {
        Shape::new(self.log_rows(), self.native_bits - self.log_rows())
    }

    /// `(row, block)` of native derived index `d = i + n·r`: for `i = h·m + l`
    /// (`h` the top `extra_rows` instance bits), row `(h << LOG_ROWS) | (r mod
    /// 2^LOG_ROWS)` and block `l + m·(r >> LOG_ROWS)`.
    #[inline]
    pub fn derived_position(&self, d: usize) -> (usize, usize) {
        let k = self.log_instances;
        let m = self.chunk_instances();
        let instance = d & (self.instances - 1);
        let r = d >> k;
        let row = ((instance / m) << LOG_ROWS) | (r & ((1 << LOG_ROWS) - 1));
        let block = (instance & (m - 1)) + m * (r >> LOG_ROWS);
        (row, block)
    }

    /// Native derived index at `(row, block)`.
    #[inline]
    pub fn derived_index(&self, row: usize, block: usize) -> usize {
        let m = self.chunk_instances();
        let instance = (row >> LOG_ROWS) * m + (block & (m - 1));
        let r = ((block / m) << LOG_ROWS) | (row & ((1 << LOG_ROWS) - 1));
        instance + (r << self.log_instances)
    }

    /// `(row, block)` of instance `instance`'s nonconstant cell `cell` (0-based):
    /// slot `(h, l mod 2)` of block `l / 2` for `instance = h·m + l`.
    #[inline]
    pub fn committed_sha_position(&self, instance: usize, cell: usize) -> (usize, usize) {
        let m = self.chunk_instances();
        let (h, l) = (instance / m, instance & (m - 1));
        ((h << LOG_ROWS) | (l & 1) << (LOG_ROWS - 1) | cell, l >> 1)
    }

    /// `(row, block)` of the committed mirror of derived tail row `sigma`
    /// (tail cell `sigma − aliases`, or the constant for `sigma = 0`).
    #[inline]
    pub fn committed_tail_position(&self, sigma: usize) -> (usize, usize) {
        let (row, block) = self.derived_position(self.h_offset + sigma);
        (row, self.sha_blocks + block - self.chunk_instances())
    }

    /// The committed block of instance `n − 1`.
    pub fn last_block(&self) -> usize {
        (self.chunk_instances() - 1) >> 1
    }

    /// The committed bit rows in the block layout, from the native committed
    /// rows (per native column, `native.rows()` bits each): the instances'
    /// cells copied word by word, the tail transposed chunk by chunk (see
    /// [`transpose_chunk`]); the reference bit walk is
    /// [`Self::committed_rows_reference`].
    pub fn committed_rows(
        &self,
        native: &IntegerMatrixLayout,
        f_rows: &[Vec<u64>],
    ) -> Vec<Vec<u64>> {
        let shape = self.shape().expect("validated geometry");
        // Only the real cells are read: whatever sits past the last tail cell
        // in the native grid is padding, not a committed source.
        let native_cells = native
            .cells()
            .min(self.f_offset + self.tail_rows - self.aliases);
        let t_f = native.row_vars;
        let n = self.instances;
        let m = self.chunk_instances();
        let groups = 1usize << self.extra_rows;
        let words = shape.rows() / 64;
        let chunks = shape.columns() / m;
        // Tail chunk `v ≥ 1` (derived blocks `m·v..m·v+m`): source of cell
        // `(i, r)` is `f_offset − aliases + i + n·(v·2^LOG_ROWS + r) − h_offset`;
        // instance `i = h·m + l` sits at block `l`, row `(h << LOG_ROWS) | r`.
        let tail_base = |v: usize| -> isize {
            (self.f_offset + n * (v << LOG_ROWS)) as isize - (self.aliases + self.h_offset) as isize
        };
        let boundary = self.local_rows - (1 << LOG_ROWS); // first tail row of chunk 1
        let build_chunk = |v: usize| -> Vec<Vec<u64>> {
            let mut out = vec![vec![0u64; words]; m];
            if v == 0 {
                return out; // committed chunk 0 is never a tail mirror
            }
            for h in 0..groups {
                transpose_chunk(
                    f_rows,
                    t_f,
                    native_cells,
                    tail_base(v) + (h * m) as isize,
                    n,
                    m,
                    h << LOG_ROWS,
                    &mut out,
                );
            }
            if v == 1 {
                // Rows below the boundary mirror SHA rows (no committed
                // cell); the aliased sources `0 < σ < aliases` are not
                // committed either, and `σ = 0` is the constant.
                for block in out.iter_mut() {
                    for h in 0..groups {
                        for row in 0..boundary {
                            let row = (h << LOG_ROWS) | row;
                            block[row / 64] &= !(1u64 << (row % 64));
                        }
                    }
                }
                let last = boundary + self.aliases / n + 1;
                for row in boundary..last.min(1 << LOG_ROWS) {
                    for i in 0..n {
                        let sigma = i + n * (row - boundary);
                        if sigma < self.aliases {
                            let (block, r) = (i & (m - 1), ((i / m) << LOG_ROWS) | row);
                            if sigma == 0 && f_rows[0][0] & 1 == 1 {
                                out[block][r / 64] |= 1u64 << (r % 64);
                            } else {
                                out[block][r / 64] &= !(1u64 << (r % 64));
                            }
                        }
                    }
                }
            }
            out
        };
        let sha_block = |block: usize| -> Vec<u64> {
            let mut out = vec![0u64; words];
            for slot in 0..2 * groups {
                let instance = (slot >> 1) * m + 2 * block + (slot & 1);
                let mut source = 1 + instance * self.local_cells;
                let end = source + self.local_cells;
                let mut row = slot << (LOG_ROWS - 1);
                while source < end && source < native_cells {
                    let (c, b) = (source >> t_f, source & ((1 << t_f) - 1));
                    let len = (end - source).min((1 << t_f) - b);
                    copy_bits(&f_rows[c], b, &mut out, row, len);
                    source += len;
                    row += len;
                }
            }
            out
        };
        #[cfg(feature = "parallel")]
        let (sha, tail): (Vec<Vec<u64>>, Vec<Vec<Vec<u64>>>) = rayon::join(
            || {
                (0..self.sha_blocks)
                    .into_par_iter()
                    .map(sha_block)
                    .collect()
            },
            || (1..chunks).into_par_iter().map(build_chunk).collect(),
        );
        #[cfg(not(feature = "parallel"))]
        let (sha, tail): (Vec<Vec<u64>>, Vec<Vec<Vec<u64>>>) = (
            (0..self.sha_blocks).map(sha_block).collect(),
            (1..chunks).map(build_chunk).collect(),
        );
        let mut rows = sha;
        for chunk in tail {
            rows.extend(chunk);
        }
        rows.truncate(shape.columns());
        while rows.len() < shape.columns() {
            rows.push(vec![0u64; words]);
        }
        rows
    }

    /// [`Self::committed_rows`] as one bit walk (the reference).
    pub fn committed_rows_reference(
        &self,
        native: &IntegerMatrixLayout,
        f_rows: &[Vec<u64>],
    ) -> Vec<Vec<u64>> {
        let shape = self.shape().expect("validated geometry");
        let native_cells = native.cells();
        let t_f = native.row_vars;
        let m = self.chunk_instances();
        let bit = |s: usize| -> bool {
            if s >= native_cells {
                return false;
            }
            let (c, b) = (s >> t_f, s & ((1 << t_f) - 1));
            f_rows[c][b / 64] >> (b % 64) & 1 == 1
        };
        let words = shape.rows() / 64;
        let build = |block: usize| -> Vec<u64> {
            let mut out = vec![0u64; words];
            for row in 0..shape.rows() {
                let source = if block < self.sha_blocks {
                    // Slot `row >> (LOG_ROWS − 1)` = `(h, l mod 2)`, the cell below.
                    let slot = row >> (LOG_ROWS - 1);
                    let cell = row & ((1 << (LOG_ROWS - 1)) - 1);
                    let instance = (slot >> 1) * m + 2 * block + (slot & 1);
                    if cell >= self.local_cells || instance >= self.instances {
                        continue;
                    }
                    1 + instance * self.local_cells + cell
                } else {
                    let d = self.derived_index(row, block - self.sha_blocks + m);
                    if d < self.h_offset {
                        continue;
                    }
                    let sigma = d - self.h_offset;
                    if sigma == 0 {
                        0
                    } else if sigma >= self.aliases && sigma < self.tail_rows {
                        self.f_offset + sigma - self.aliases
                    } else {
                        continue;
                    }
                };
                if bit(source) {
                    out[row / 64] |= 1u64 << (row % 64);
                }
            }
            out
        };
        #[cfg(feature = "parallel")]
        {
            (0..shape.columns()).into_par_iter().map(build).collect()
        }
        #[cfg(not(feature = "parallel"))]
        {
            (0..shape.columns()).map(build).collect()
        }
    }

    /// The derived bit rows in the block layout, from the native derived
    /// rows: chunk `m` (blocks `n·m..n·m+n`) is the transpose of the
    /// `2^LOG_ROWS × n` bit matrix whose row `r` is the native `n`-bit word at
    /// `n·(m·2^LOG_ROWS + r)`. The reference bit walk is
    /// [`Self::derived_rows_reference`].
    pub fn derived_rows(&self, native: &IntegerMatrixLayout, h_rows: &[Vec<u64>]) -> Vec<Vec<u64>> {
        let shape = self.shape().expect("validated geometry");
        let native_cells = native.cells();
        let t_h = native.row_vars;
        let n = self.instances;
        let m = self.chunk_instances();
        let words = shape.rows() / 64;
        let chunks = shape.columns() / m;
        let build_chunk = |v: usize| -> Vec<Vec<u64>> {
            let mut out = vec![vec![0u64; words]; m];
            for h in 0..1usize << self.extra_rows {
                transpose_chunk(
                    h_rows,
                    t_h,
                    native_cells,
                    (n * (v << LOG_ROWS) + h * m) as isize,
                    n,
                    m,
                    h << LOG_ROWS,
                    &mut out,
                );
            }
            out
        };
        #[cfg(feature = "parallel")]
        let chunks_out: Vec<Vec<Vec<u64>>> = (0..chunks).into_par_iter().map(build_chunk).collect();
        #[cfg(not(feature = "parallel"))]
        let chunks_out: Vec<Vec<Vec<u64>>> = (0..chunks).map(build_chunk).collect();
        let mut rows = Vec::with_capacity(shape.columns());
        for chunk in chunks_out {
            rows.extend(chunk);
        }
        rows
    }

    /// [`Self::derived_rows`] as one bit walk (the reference).
    pub fn derived_rows_reference(
        &self,
        native: &IntegerMatrixLayout,
        h_rows: &[Vec<u64>],
    ) -> Vec<Vec<u64>> {
        let shape = self.shape().expect("validated geometry");
        let native_cells = native.cells();
        let t_h = native.row_vars;
        let words = shape.rows() / 64;
        let build = |block: usize| -> Vec<u64> {
            let mut out = vec![0u64; words];
            for row in 0..shape.rows() {
                let d = self.derived_index(row, block);
                if d >= native_cells {
                    continue;
                }
                let (c, b) = (d >> t_h, d & ((1 << t_h) - 1));
                if h_rows[c][b / 64] >> (b % 64) & 1 == 1 {
                    out[row / 64] |= 1u64 << (row % 64);
                }
            }
            out
        };
        #[cfg(feature = "parallel")]
        {
            (0..shape.columns()).into_par_iter().map(build).collect()
        }
        #[cfg(not(feature = "parallel"))]
        {
            (0..shape.columns()).map(build).collect()
        }
    }
}

/// Transposes the `2^LOG_ROWS × width` bit matrix whose row `r` is the
/// `width` bits at bit `base + stride·r` of the column-major native bit
/// sequence (`t_nat` bits per native column): `out[i]` receives bit `i` of
/// row `r` at row `row_offset + r`. Bits at negative offsets or past
/// `native_cells` read as zero. A row is read 128 bits at a time
/// ([`read_bits`]: any alignment, across native columns), the groups in
/// parallel; eight rows at a time, the byte columns of a group are 8×8 tiles.
#[allow(clippy::too_many_arguments)]
fn transpose_chunk(
    native: &[Vec<u64>],
    t_nat: usize,
    native_cells: usize,
    base: isize,
    stride: usize,
    width: usize,
    row_offset: usize,
    out: &mut [Vec<u64>],
) {
    debug_assert!(width.is_power_of_two() && width >= 8 && out.len() == width && stride >= width);
    debug_assert!(row_offset % 64 == 0);
    let group_width = width.min(128);
    let group = |g: usize, out: &mut [Vec<u64>]| {
        let bytes = group_width / 8;
        let mut words = [0u128; 8];
        for r in (0..1usize << LOG_ROWS).step_by(8) {
            for (q, word) in words.iter_mut().enumerate() {
                let offset = base + (stride * (r + q) + 128 * g) as isize;
                *word = read_bits(native, t_nat, native_cells, offset, group_width);
            }
            let row = row_offset + r;
            let shift = row % 64;
            for b in 0..bytes {
                let mut tile = 0u64;
                for (q, word) in words.iter().enumerate() {
                    tile |= (((*word >> (8 * b)) & 0xff) as u64) << (8 * q);
                }
                if tile == 0 {
                    continue;
                }
                let tile = crate::ligerito::transpose_8x8_bits(tile);
                for j in 0..8 {
                    let byte = (tile >> (8 * j)) & 0xff;
                    out[8 * b + j][row / 64] |= byte << shift;
                }
            }
        }
    };
    if width <= 128 {
        group(0, out);
        return;
    }
    #[cfg(feature = "parallel")]
    out.par_chunks_mut(128).enumerate().for_each(|(g, chunk)| group(g, chunk));
    #[cfg(not(feature = "parallel"))]
    out.chunks_mut(128).enumerate().for_each(|(g, chunk)| group(g, chunk));
}

/// `len ≤ 128` bits from bit `offset` of the column-major native bit
/// sequence (`t_nat` bits per native column), bit `j` of the result at
/// offset `offset + j`; bits at negative offsets or past `native_cells` are
/// zero.
fn read_bits(native: &[Vec<u64>], t_nat: usize, native_cells: usize, offset: isize, len: usize) -> u128 {
    debug_assert!(len <= 128);
    let column_bits = 1usize << t_nat;
    let mut out = 0u128;
    let mut got = 0usize;
    while got < len {
        let at = offset + got as isize;
        if at < 0 {
            got += ((-at) as usize).min(len - got);
            continue;
        }
        let at = at as usize;
        if at >= native_cells {
            break;
        }
        let (c, b) = (at >> t_nat, at & (column_bits - 1));
        let (w, sh) = (b / 64, b % 64);
        let take = (64 - sh).min(len - got).min(column_bits - b).min(native_cells - at);
        let mut chunk = native[c][w] >> sh;
        if take < 64 {
            chunk &= (1u64 << take) - 1;
        }
        out |= (chunk as u128) << got;
        got += take;
    }
    out
}

/// ORs `len` bits of `src` from bit `src_bit` into `dst` at bit `dst_bit`,
/// 64 at a time (`dst`'s target bits are zero beforehand).
fn copy_bits(src: &[u64], src_bit: usize, dst: &mut [u64], dst_bit: usize, len: usize) {
    let mut done = 0;
    while done < len {
        let take = (len - done).min(64);
        let s = src_bit + done;
        let (sw, sb) = (s / 64, s % 64);
        let mut chunk = src[sw] >> sb;
        if sb != 0 && sw + 1 < src.len() {
            chunk |= src[sw + 1] << (64 - sb);
        }
        if take < 64 {
            chunk &= (1u64 << take) - 1;
        }
        let d = dst_bit + done;
        let (dw, db) = (d / 64, d % 64);
        dst[dw] |= chunk << db;
        if db != 0 && db + take > 64 {
            dst[dw + 1] |= chunk >> (64 - db);
        }
        done += take;
    }
}

impl Encoding<[u8]> for ChainedGeometry {
    fn encode(&self) -> impl AsRef<[u8]> {
        let mut bytes = Vec::with_capacity(11 * 8);
        for value in [
            self.log_instances,
            self.instances,
            self.local_rows,
            self.local_cells,
            self.tail_rows,
            self.aliases,
            self.h_offset,
            self.f_offset,
            self.native_bits,
            self.sha_blocks,
            self.log_rows(),
        ] {
            bytes.extend_from_slice(&(value as u64).to_le_bytes());
        }
        bytes
    }
}

/// A claim on the derived grid of a chained map, opened against the
/// block-layout commitment of its sources.
pub struct ChainedStatement<'a> {
    claim_params: BitZParams,
    geometry: ChainedGeometry,
    parts: ChainedPackedSourceParts<'a>,
    tail: ChainedSourceTail<'a>,
    map_digest: [u8; 32],
    claim: &'a LinearClaim,
    /// The claim is the split claim ([`super::split`]) on the block grid's
    /// block-diagonal doubling: one more row and column variable, opened
    /// one diagonal block at a time.
    split: bool,
}

impl<'a> ChainedStatement<'a> {
    pub fn new(
        claim_params: BitZParams,
        geometry: ChainedGeometry,
        parts: ChainedPackedSourceParts<'a>,
        tail: ChainedSourceTail<'a>,
        map_digest: [u8; 32],
        claim: &'a LinearClaim,
    ) -> Result<Self, ChainedError> {
        let shape = geometry.shape().map_err(|_| ChainedError::Width)?;
        if *claim_params.shape() != shape {
            return Err(ChainedError::ParameterMismatch);
        }
        claim
            .validate(&claim_params)
            .map_err(|_| ChainedError::Claim)?;
        Ok(Self {
            claim_params,
            geometry,
            parts,
            tail,
            map_digest,
            claim,
            split: false,
        })
    }

    /// [`Self::new`] for a split claim ([`super::split::split_claim`]) on the
    /// block grid's block-diagonal doubling: `claim_params` is
    /// [`super::split::split_params`] of the block grid.
    pub fn new_split(
        claim_params: BitZParams,
        geometry: ChainedGeometry,
        parts: ChainedPackedSourceParts<'a>,
        tail: ChainedSourceTail<'a>,
        map_digest: [u8; 32],
        claim: &'a LinearClaim,
    ) -> Result<Self, ChainedError> {
        let shape = geometry.shape().map_err(|_| ChainedError::Width)?;
        let doubled = super::split::split_shape(&shape).map_err(|_| ChainedError::Width)?;
        if *claim_params.shape() != doubled {
            return Err(ChainedError::ParameterMismatch);
        }
        claim
            .validate(&claim_params)
            .map_err(|_| ChainedError::Claim)?;
        Ok(Self {
            claim_params,
            geometry,
            parts,
            tail,
            map_digest,
            claim,
            split: true,
        })
    }

    pub fn geometry(&self) -> &ChainedGeometry {
        &self.geometry
    }

    pub fn claim_params(&self) -> &BitZParams {
        &self.claim_params
    }

    /// The claim grid: the block grid, or its doubling for a split claim.
    pub fn shape(&self) -> Shape {
        *self.claim_params.shape()
    }

    /// The committed block grid.
    pub fn committed_shape(&self) -> Shape {
        self.geometry.shape().expect("checked at construction")
    }

    /// The bytes both roles bind after the root.
    pub(crate) fn frame(&self) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(Encoding::<[u8]>::encode(&self.claim_params).as_ref());
        frame.extend_from_slice(Encoding::<[u8]>::encode(&self.geometry).as_ref());
        frame.extend_from_slice(&self.map_digest);
        if self.split {
            frame.extend_from_slice(b"bitz/chained-split/v1");
        }
        frame
    }

    /// Per sub-block `v`, top instance bits `h` and local source column `c`:
    /// `Σ_{r ∈ rows(c), r div 2^LOG_ROWS = v} u1[(h << LOG_ROWS) | r mod 2^LOG_ROWS]`.
    fn local_sums(&self, map: &PreparedVirtualMap, u1: &[Gf]) -> [Vec<Vec<Gf>>; 2] {
        let groups = 1usize << self.geometry.extra_rows;
        let mask = (1usize << LOG_ROWS) - 1;
        let mut sums = [
            vec![vec![Gf::zero(); map.cols()]; groups],
            vec![vec![Gf::zero(); map.cols()]; groups],
        ];
        for c in 0..map.cols() {
            if let Some(rows) = map.matrix().column_rows(c) {
                for &r in rows {
                    let (v, low) = (r >> LOG_ROWS, r & mask);
                    for (h, sums_h) in sums[v].iter_mut().enumerate() {
                        sums_h[c] += u1[(h << LOG_ROWS) | low];
                    }
                }
            }
        }
        sums
    }

    /// The row vector of one (slot `u`, sub-block `v`) term: in every group
    /// `h` (or only `only`), the local sum of the cell each row of slot
    /// `(h, u)` holds, zero elsewhere and past the cells.
    fn row_vector(&self, sums: &[Vec<Gf>], u: usize, only: Option<usize>) -> Vec<Gf> {
        let mut rows = vec![Gf::zero(); 1 << self.geometry.log_rows()];
        for (h, sums_h) in sums.iter().enumerate() {
            if only.is_some_and(|only| only != h) {
                continue;
            }
            let base = (h << LOG_ROWS) | (u << (LOG_ROWS - 1));
            for cell in 0..self.geometry.local_cells {
                rows[base + cell] = sums_h[cell + 1];
            }
        }
        rows
    }

    /// Rewrites the GKR's factored claim on the derived grid into the sum
    /// of tensors on the committed grid.
    pub fn transpose_query(&self, query: OpeningQuery) -> Result<OpeningQuery, ChainedError> {
        let OpeningQuery::InnerProduct { claim } = query else {
            return Err(ChainedError::UnsupportedQuery);
        };
        let (u1, u2) = (claim.row_weights(), claim.column_weights());
        let claim_shape = self.shape();
        if u1.len() != claim_shape.rows() || u2.len() != claim_shape.columns() {
            return Err(ChainedError::Claim);
        }
        let shape = self.committed_shape();
        // A split claim's grid is block-diagonal (the off-diagonal blocks are
        // zero): each diagonal block is the block grid under its own row and
        // column weights.
        let terms = if self.split {
            let (rows, cols) = (shape.rows(), shape.columns());
            let mut terms = self.block_terms(&u1[..rows], &u2[..cols])?;
            terms.extend(self.block_terms(&u1[rows..], &u2[cols..])?);
            terms
        } else {
            self.block_terms(u1, u2)?
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.frame());
        hasher.update(Encoding::<[u8]>::encode(&claim).as_ref());
        let binding = hasher.finalize().as_bytes().to_vec();
        let claim = SumClaimGf::from_shape(&shape, terms, claim.target(), binding)
            .map_err(|_| ChainedError::Claim)?;
        Ok(OpeningQuery::InnerProductSum { claim })
    }

    /// The tensors on the committed block grid of one factored claim
    /// `u1 ⊗ u2` on the block grid.
    fn block_terms(&self, u1: &[Gf], u2: &[Gf]) -> Result<Vec<(Vec<Gf>, Vec<Gf>)>, ChainedError> {
        let shape = self.committed_shape();
        let g = &self.geometry;
        let (n, blocks) = (g.instances, shape.columns());
        let m = g.chunk_instances();
        let groups = 1usize << g.extra_rows;
        let block_weight = |b: usize| if b < blocks { u2[b] } else { Gf::zero() };
        let mut terms: Vec<(Vec<Gf>, Vec<Gf>)> = Vec::with_capacity(24);

        // The local relation and the chain link: instance `h·m + 2β + u`'s
        // cells feed its own rows (blocks `2β + u + m·v`, rows of group `h`)
        // and the next instance's.
        let local = self.local_sums(self.parts.local, u1);
        let prev = self.local_sums(self.parts.prev, u1);
        for u in 0..2 {
            for v in 0..2 {
                let cols: Vec<Gf> = (0..blocks)
                    .map(|beta| {
                        let low = 2 * beta + u;
                        if low < m {
                            block_weight(low + m * v)
                        } else {
                            Gf::zero()
                        }
                    })
                    .collect();
                terms.push((self.row_vector(&local[v], u, None), cols));
                let cols: Vec<Gf> = (0..blocks)
                    .map(|beta| {
                        let low = 2 * beta + u;
                        if low + 1 < m {
                            block_weight(low + 1 + m * v)
                        } else {
                            Gf::zero()
                        }
                    })
                    .collect();
                terms.push((self.row_vector(&prev[v], u, None), cols));
            }
        }
        // The chain link across groups: instance `(h, m − 1)` (slot `(h, 1)`
        // of the last block) feeds instance `(h + 1, 0)`'s rows.
        if g.extra_rows > 0 {
            for v in 0..2 {
                let mut rows = vec![Gf::zero(); shape.rows()];
                for h in 0..groups - 1 {
                    let base = (h << LOG_ROWS) | (1 << (LOG_ROWS - 1));
                    for cell in 0..g.local_cells {
                        rows[base + cell] = prev[v][h + 1][cell + 1];
                    }
                }
                let mut cols = vec![Gf::zero(); blocks];
                cols[g.last_block()] = block_weight(m * v);
                terms.push((rows, cols));
            }
        }
        // The last instance's rows from its own cells (slot `(groups − 1, 1)`
        // of the last block).
        let last = self.local_sums(self.parts.last, u1);
        for v in 0..2 {
            let mut cols = vec![Gf::zero(); blocks];
            cols[g.last_block()] = block_weight(m - 1 + m * v);
            terms.push((self.row_vector(&last[v], 1, Some(groups - 1)), cols));
        }
        // The tail: only its own cells (`aliases ≤ σ < tail_rows`) sit at the
        // mirror of their derived rows; every other mirror position (the SHA
        // rows above the boundary, the aliased rows `0 < σ < aliases`, the
        // rows past the tail's end) holds no source and weighs nothing, as in
        // the dense transpose. Derived indices `[lo, hi)` meet chunk `c` in
        // the lexicographic `(row, instance)` range `[p_lo, p_hi)` of
        // `p = n·row + instance`: whole chunks share one `u1` tensor, a
        // partial one takes a row-range tensor and, per partial row, one
        // tensor per group its instances fill completely or in part.
        {
            let lo = g.h_offset + g.aliases;
            let hi = g.h_offset + g.tail_rows;
            let chunk_cells = n << LOG_ROWS;
            let committed = |derived_block: usize| derived_block - m + g.sha_blocks;
            let mut whole_chunks = false;
            let mut full_cols = vec![Gf::zero(); blocks];
            // Columns of chunk `c` for the low instance bits `keep` admits.
            let chunk_cols = |c: usize, keep: &dyn Fn(usize) -> bool| -> Vec<Gf> {
                let mut cols = vec![Gf::zero(); blocks];
                for low in 0..m {
                    let b = m * c + low;
                    if b < blocks && keep(low) {
                        cols[committed(b)] = u2[b];
                    }
                }
                cols
            };
            // Local row `r`'s instances `[a, b)`: one tensor per group they
            // fill in part, one for the groups they fill completely.
            let partial_row = |terms: &mut Vec<(Vec<Gf>, Vec<Gf>)>, c: usize, r: usize, a: usize, b: usize| {
                let mut full = vec![Gf::zero(); shape.rows()];
                let mut any_full = false;
                for h in a / m..=(b - 1) / m {
                    let (from, to) = (a.max(h * m) - h * m, b.min((h + 1) * m) - h * m);
                    let row = (h << LOG_ROWS) | r;
                    if from == 0 && to == m {
                        full[row] = u1[row];
                        any_full = true;
                    } else {
                        let mut rows = vec![Gf::zero(); shape.rows()];
                        rows[row] = u1[row];
                        terms.push((rows, chunk_cols(c, &|low| low >= from && low < to)));
                    }
                }
                if any_full {
                    terms.push((full, chunk_cols(c, &|_| true)));
                }
            };
            if lo < hi {
                for c in lo / chunk_cells..=(hi - 1) / chunk_cells {
                    let start = c * chunk_cells;
                    let p_lo = lo.max(start) - start;
                    let p_hi = hi.min(start + chunk_cells) - start;
                    if p_lo == 0 && p_hi == chunk_cells {
                        whole_chunks = true;
                        for low in 0..m {
                            let b = m * c + low;
                            if b < blocks {
                                full_cols[committed(b)] = u2[b];
                            }
                        }
                        continue;
                    }
                    let (r0, r1) = (p_lo.div_ceil(n), p_hi / n);
                    if r0 < r1 {
                        let mut rows = vec![Gf::zero(); shape.rows()];
                        for h in 0..groups {
                            let base = h << LOG_ROWS;
                            rows[base + r0..base + r1].copy_from_slice(&u1[base + r0..base + r1]);
                        }
                        terms.push((rows, chunk_cols(c, &|_| true)));
                    }
                    let same_row = p_lo / n == p_hi / n;
                    if p_lo % n != 0 {
                        let (r, a) = (p_lo / n, p_lo % n);
                        let b = if same_row { p_hi % n } else { n };
                        partial_row(&mut terms, c, r, a, b);
                    }
                    if p_hi % n != 0 && !(p_lo % n != 0 && same_row) {
                        partial_row(&mut terms, c, p_hi / n, 0, p_hi % n);
                    }
                }
            }
            if whole_chunks {
                terms.push((u1.to_vec(), full_cols));
            }
        }
        // The digest aliases: the last instance's cells the tail reads.
        let mut alias_rows = vec![Gf::zero(); shape.rows()];
        let mut alias_cols = vec![Gf::zero(); blocks];
        for sigma in 1..g.aliases {
            let source = self.tail.aliases[sigma];
            if source == 0 || source >= g.f_offset {
                return Err(ChainedError::Tail);
            }
            let (instance, cell) = ((source - 1) / g.local_cells, (source - 1) % g.local_cells);
            let (row, block) = g.committed_sha_position(instance, cell);
            if block != g.last_block() {
                return Err(ChainedError::Tail);
            }
            if let Some(rows) = self.tail.map.matrix().column_rows(sigma) {
                for &j in rows {
                    let (dr, db) = g.derived_position(g.h_offset + j);
                    alias_rows[row] += u1[dr] * block_weight(db);
                }
            }
        }
        alias_cols[g.last_block()] = Gf::one();
        terms.push((alias_rows, alias_cols));
        // The constant: every instance's rows from source column 0 (the
        // tail's row 0 too, below).
        let first = self.local_sums(self.parts.first, u1);
        let mut kappa = Gf::zero();
        for v in 0..2 {
            let mut instance_sum = Gf::zero();
            for low in 0..m {
                instance_sum += block_weight(low + m * v);
            }
            for local_h in &local[v] {
                kappa += local_h[0] * instance_sum;
            }
            kappa += first[v][0][0] * block_weight(m * v);
            kappa += last[v][groups - 1][0] * block_weight(m - 1 + m * v);
        }
        // Tail row 0 is the constant's own mirror (`aliases[0] = 0`), outside
        // the tail term.
        let (dr, db) = g.derived_position(g.h_offset);
        kappa += u1[dr] * block_weight(db);
        let (row0, block0) = g.committed_tail_position(0);
        let mut const_rows = vec![Gf::zero(); shape.rows()];
        const_rows[row0] = kappa;
        let mut const_cols = vec![Gf::zero(); blocks];
        const_cols[block0] = Gf::one();
        terms.push((const_rows, const_cols));
        Ok(terms)
    }
}

impl BitZProver {
    /// Proves the claim on the derived grid `derived_rows` (block layout)
    /// against `hint`, the block-layout commitment to the sources.
    pub fn prove_chained(
        &self,
        statement: &ChainedStatement<'_>,
        pcs: &Pcs,
        hint: &FlockCommitHint,
        derived_rows: &[Vec<u64>],
        transcript: &mut ProverState,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        crate::utils::parallel::in_pool(|| {
            self.prove_chained_in_pool(statement, pcs, hint, derived_rows, transcript, ood)
        })
    }

    fn prove_chained_in_pool(
        &self,
        statement: &ChainedStatement<'_>,
        pcs: &Pcs,
        hint: &FlockCommitHint,
        derived_rows: &[Vec<u64>],
        transcript: &mut ProverState,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        let shape = statement.shape();
        if *self.params() != statement.claim_params
            || pcs.bit_len() != 1usize << statement.committed_shape().log_bits()
        {
            return Err(ProveError::Chained(ChainedError::ParameterMismatch));
        }
        if derived_rows.len() != shape.columns()
            || derived_rows
                .iter()
                .any(|row| row.len() * 64 != shape.rows())
        {
            return Err(ProveError::Witness);
        }
        let root = Root(*hint.root());
        transcript.public_message(CHAINED_STATEMENT_LABEL);
        transcript.public_message(&root.0);
        transcript.public_message(statement.frame().as_slice());
        transcript.public_message(statement.claim);

        super::trace_start();
        let started = std::time::Instant::now();
        let shape = statement.shape();
        // The opening's binary sumcheck runs over the committed block grid.
        let committed = statement.committed_shape();
        let binary = (committed.log_rows(), committed.log_columns());
        let native = pcs
            .native_schedule(Some(shape), Some(binary), ood)
            .map_err(|_| ProveError::Opening(crate::bitz::pcs::ProveError::Internal))?;
        transcript
            .start_native(native)
            .map_err(|_| ProveError::Opening(crate::bitz::pcs::ProveError::Internal))?;
        let fold = self
            .send_fold(statement.claim, derived_rows, transcript)
            .map_err(ProveError::Fold)?;
        super::trace("fold+images", started);
        super::size_mark("folds", transcript);
        let started = std::time::Instant::now();
        let layout = IntegerMatrixLayout {
            row_vars: shape.log_rows(),
            col_vars: shape.log_columns(),
        };
        let packed = crate::ligerito::pack_columns_from_rows(&layout, derived_rows);
        let query = reduce::gkr_reduce_prove_packed(transcript, &fold, &shape, &packed)
            .map_err(ProveError::Reduction)?;
        drop(packed);
        super::trace("gkr", started);
        super::size_mark("product tree (GKR)", transcript);
        let started = std::time::Instant::now();
        let query = statement
            .transpose_query(query)
            .map_err(ProveError::Chained)?;
        super::trace("transpose (structured)", started);
        let started = std::time::Instant::now();
        let result = pcs
            .prove_lin(hint, &query, StatementBinding::Bind, transcript, ood)
            .map_err(ProveError::Opening);
        super::trace("opening (all)", started);
        result
    }
}

impl BitZVerifier {
    /// Checks a [`BitZProver::prove_chained`] proof, consuming the transcript.
    pub fn verify_chained(
        &self,
        statement: &ChainedStatement<'_>,
        pcs: &Pcs,
        com: Root,
        transcript: VerifierState<'_>,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        crate::utils::parallel::in_pool(|| {
            self.verify_chained_in_pool(statement, pcs, com, transcript, ood)
        })
    }

    fn verify_chained_in_pool(
        &self,
        statement: &ChainedStatement<'_>,
        pcs: &Pcs,
        com: Root,
        mut transcript: VerifierState<'_>,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        let shape = statement.shape();
        if *self.params() != statement.claim_params
            || pcs.bit_len() != 1usize << statement.committed_shape().log_bits()
        {
            return Err(VerifyError::Chained(ChainedError::ParameterMismatch));
        }
        let row_images = super::fold::row_images_alongside(
            self.comb(),
            statement.claim,
            self.params.row_bound(),
            || {
                transcript.public_message(CHAINED_STATEMENT_LABEL);
                transcript.public_message(&com.0);
                transcript.public_message(statement.frame().as_slice());
                transcript.public_message(statement.claim);
            },
        );

        let started = std::time::Instant::now();
        let shape = statement.shape();
        // The opening's binary sumcheck runs over the committed block grid.
        let committed = statement.committed_shape();
        let binary = (committed.log_rows(), committed.log_columns());
        let native = pcs
            .native_schedule(Some(shape), Some(binary), ood)
            .map_err(|_| VerifyError::Opening(crate::bitz::pcs::VerifyError::Internal))?;
        transcript
            .start_native(native)
            .map_err(|_| VerifyError::Opening(crate::bitz::pcs::VerifyError::Internal))?;
        let fold = self
            .receive_fold_for_verify_with(statement.claim, row_images, &mut transcript)
            .map_err(VerifyError::Fold)?;
        super::trace("v: fold", started);
        let started = std::time::Instant::now();
        let query = reduce::gkr_reduce_verify(&mut transcript, &fold, &shape)
            .map_err(VerifyError::Reduction)?;
        super::trace("v: gkr", started);
        let started = std::time::Instant::now();
        let query = statement
            .transpose_query(query)
            .map_err(VerifyError::Chained)?;
        super::trace("v: transpose (structured)", started);
        let started = std::time::Instant::now();
        pcs.verify_lin(&com, &query, StatementBinding::Bind, &mut transcript, ood)
            .map_err(VerifyError::Opening)?;
        super::trace("v: opening", started);
        transcript
            .check_eof()
            .map_err(|_| VerifyError::TrailingData)
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn geometry(instances: usize, extra_rows: usize) -> ChainedGeometry {
        // SHA-like: 20_457 derived rows and 6_888 nonconstant cells per
        // instance, a 300_000-row identity tail with 257 aliases; the top
        // `extra_rows` instance bits in the row index.
        let log_instances = instances.ilog2() as usize;
        let local_rows = 20_457;
        let local_cells = 6_888;
        let tail_rows = 300_000;
        let h_offset = local_rows * instances;
        let f_offset = 1 + local_cells * instances;
        let native_bits = (h_offset + tail_rows).next_power_of_two().ilog2() as usize;
        ChainedGeometry {
            log_instances,
            instances,
            local_rows,
            local_cells,
            tail_rows,
            aliases: 257,
            h_offset,
            f_offset,
            native_bits,
            sha_blocks: instances >> (extra_rows + 1),
            extra_rows,
        }
    }

    fn random_rows(state: &mut u64, layout: &IntegerMatrixLayout) -> Vec<Vec<u64>> {
        (0..layout.cols())
            .map(|_| (0..layout.rows() / 64).map(|_| xorshift(state)).collect())
            .collect()
    }

    #[test]
    fn transposed_gathers_match_the_bit_walks() {
        // From 512 instances the 257 aliases leave the tail's reads off the
        // instance-row word; at 4096 an instance row spans two native columns.
        let cases = [8usize, 64, 128, 256, 512, 1024, 4096]
            .into_iter()
            .flat_map(|n| [0usize, 2, 4].into_iter().map(move |e| (n, e)))
            .filter(|&(n, e)| e + 3 <= n.ilog2() as usize);
        for (instances, extra) in cases {
            let g = geometry(instances, extra);
            let mut state = 0x0123_4567_89ab_cdefu64 ^ instances as u64;
            let native_h = IntegerMatrixLayout {
                row_vars: 11,
                col_vars: g.native_bits - 11,
            };
            let f_bits = (g.f_offset + g.tail_rows - g.aliases)
                .next_power_of_two()
                .ilog2() as usize;
            let native_f = IntegerMatrixLayout {
                row_vars: 11,
                col_vars: f_bits - 11,
            };
            let h_rows = random_rows(&mut state, &native_h);
            let f_rows = random_rows(&mut state, &native_f);
            assert_eq!(
                g.derived_rows(&native_h, &h_rows),
                g.derived_rows_reference(&native_h, &h_rows),
                "derived, n = {instances}, e = {extra}"
            );
            let (got, want) = (
                g.committed_rows(&native_f, &f_rows),
                g.committed_rows_reference(&native_f, &f_rows),
            );
            assert_eq!(
                got.len(),
                want.len(),
                "committed block count, n = {instances}, e = {extra}"
            );
            for (block, (a, b)) in got.iter().zip(&want).enumerate() {
                for (w, (x, y)) in a.iter().zip(b).enumerate() {
                    assert_eq!(
                        x,
                        y,
                        "committed n = {instances}, e = {extra}: block {block} (sha_blocks {}) word {w} (rows {}..): got {x:#x} want {y:#x}",
                        g.sha_blocks,
                        w * 64
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;
    use circuit::linear_map::CscMatrix;

    /// Rows of the synthetic local maps: one more than a block.
    const LOCAL_ROWS: usize = (1 << LOG_ROWS) + 1;
    /// Their source columns: the constant and two cells.
    const LOCAL_COLUMNS: usize = 3;
    const TAIL_ROWS: usize = 300;

    fn map(rows: usize, columns: usize, entries: &[(usize, usize)]) -> PreparedVirtualMap {
        let mut table = vec![Vec::new(); rows];
        for &(row, column) in entries {
            table[row].push(column);
        }
        PreparedVirtualMap::from_implicit(
            CscMatrix::try_from_binary_rows(columns, table).expect("csr"),
        )
        .expect("map")
    }

    /// The four local maps with `rows` rows; `prev` and `first` take the
    /// given entries.
    fn locals(
        rows: usize,
        prev: &[(usize, usize)],
        first: &[(usize, usize)],
    ) -> [PreparedVirtualMap; 4] {
        [
            map(
                rows,
                LOCAL_COLUMNS,
                &[(0, 0), (1, 1), (2, 2), (rows - 1, 1)],
            ),
            map(rows, LOCAL_COLUMNS, prev),
            map(rows, LOCAL_COLUMNS, first),
            map(rows, LOCAL_COLUMNS, &[(9, 0), (9, 2)]),
        ]
    }

    /// An alias prefix of length `len` for `n` instances: the constant, then
    /// reads cycling over the last instance's cells.
    fn digest(n: usize, len: usize) -> Vec<usize> {
        let first = 1 + (n - 1) * (LOCAL_COLUMNS - 1);
        (0..len)
            .map(|sigma| {
                if sigma == 0 {
                    0
                } else {
                    first + (sigma - 1) % (LOCAL_COLUMNS - 1)
                }
            })
            .collect()
    }

    /// `ChainedGeometry::new` on `n` instances of the maps with an identity
    /// tail whose alias prefix is `aliases`, at the narrowest width the
    /// grids admit.
    fn geometry(
        n: usize,
        [local, prev, first, last]: &[PreparedVirtualMap; 4],
        aliases: &[usize],
    ) -> Result<ChainedGeometry, ChainedError> {
        let identity: Vec<(usize, usize)> = (0..TAIL_ROWS).map(|row| (row, row)).collect();
        let tail_map = map(TAIL_ROWS, TAIL_ROWS, &identity);
        let parts = ChainedPackedSourceParts {
            local,
            prev,
            first,
            last,
            instances: n,
        };
        let tail = ChainedSourceTail {
            map: &tail_map,
            row_offset: local.rows() * n,
            source_offset: 1 + (LOCAL_COLUMNS - 1) * n,
            aliases,
        };
        let cells = local.rows() * n + TAIL_ROWS;
        let native_bits =
            (n.ilog2() as usize + LOG_ROWS + 1).max(cells.next_power_of_two().ilog2() as usize);
        ChainedGeometry::new(&parts, &tail, native_bits)
    }

    #[test]
    fn geometry_admits_only_what_the_tensors_carry() {
        let good = locals(LOCAL_ROWS, &[(5, 1), (5, 2)], &[(7, 0)]);
        for n in [8usize, 16, 128, 256, 512, 4096] {
            assert!(geometry(n, &good, &digest(n, 257)).is_ok(), "n = {n}");
        }
        let aliases = digest(8, 257);
        // The transposes read an instance row in whole bytes.
        for n in [2usize, 4, 12] {
            assert_eq!(
                geometry(n, &good, &digest(n, 257)),
                Err(ChainedError::Instances),
                "n = {n}"
            );
        }
        // The prover's layout starts the tail inside the second sub-block.
        for rows in [(1 << LOG_ROWS) - 1, 2 << LOG_ROWS] {
            let local_rows = locals(rows, &[(5, 1), (5, 2)], &[(7, 0)]);
            assert_eq!(
                geometry(8, &local_rows, &aliases),
                Err(ChainedError::LocalRows),
                "{rows} rows"
            );
        }
        // The tail cells may start anywhere in an instance row.
        assert!(geometry(8, &good, &digest(8, 258)).is_ok());
        // Tail row 0 is not the constant.
        let mut shifted = aliases.clone();
        shifted[0] = 1;
        assert_eq!(geometry(8, &good, &shifted), Err(ChainedError::Tail));
        // A digest alias reads the constant, the first instance's block or
        // a tail cell.
        for source in [0, 1, 1 + (LOCAL_COLUMNS - 1) * 8] {
            let mut stray = aliases.clone();
            stray[1] = source;
            assert_eq!(
                geometry(8, &good, &stray),
                Err(ChainedError::Tail),
                "source {source}"
            );
        }
        // The chain link reads the constant.
        let prev_constant = locals(LOCAL_ROWS, &[(5, 0), (5, 2)], &[(7, 0)]);
        assert_eq!(
            geometry(8, &prev_constant, &aliases),
            Err(ChainedError::Boundary)
        );
        // The first instance's boundary map reads a nonconstant cell.
        let first_cell = locals(LOCAL_ROWS, &[(5, 1), (5, 2)], &[(7, 0), (8, 1)]);
        assert_eq!(
            geometry(8, &first_cell, &aliases),
            Err(ChainedError::Boundary)
        );
    }
}
