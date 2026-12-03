use circuit::linear_map::CscMatrix;
use std::{
    array,
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use circuit::integer_storage::IntegerTable;
use circuit::linear_map::{CsrBuilder, CsrMatrix, IndexedCoefficients};
use circuit::{
    constraints::ConstraintGenerator,
    ecdsa::EcdsaCircuit,
    linear_map::circuit::{WengertGenerator, WengertTape},
    sha256,
};
use field::{CtOrd, IntegerOps, Uint, WideMul, ZRef};

use super::error;
use {
    crate::pcs::IntegerMatrixLayout,
    circuit::linear_map::binary::{
        ChainedPackedSourceParts, ChainedSourceTail, PreparedVirtualMap, VirtualMap,
    },
};

pub(crate) const SHA_H: usize = 20_457;
pub(crate) const SHA_F: usize = 512 + sha256::COMPRESSION_HINT_BITS;
pub(crate) const SHA_ROWS: usize = 184;
pub(crate) const P_INPUT_ALIAS: usize = 257;
/// Row variables of the dense opening's claim grid at λ = 100. The opening
/// sends one integer fold per claim-grid column, so the grid takes as many
/// rows as a narrower projection modulus allows (see
/// [`PreparedSha256Ecdsa::modulus_bits`]: `q < 2^110` here). At λ = 128 the
/// grid keeps the 113-bit modulus (14 rows): every bit taken off `q` there
/// would be paid back in grinding on the prime and on each sumcheck round.
const DENSE_CLAIM_LOG_ROWS: usize = 17;
/// The widest projection modulus whose residues one fold carries: `q < 2^113`.
const MAX_MODULUS_BITS: u32 = 113;
/// The projection modulus's width under [`PreparedSha256Ecdsa::with_split_modulus`]:
/// `q ∈ [2^125, 2^126)`, the widest BitZ's parameters take.
const SPLIT_MODULUS_BITS: u32 = 126;
/// The most compressions that take the structured opening by default. Past
/// them its `2^14`-row grid sends more column folds than the dense grid's
/// `2^17` rows (proof bytes); [`PreparedSha256Ecdsa::with_structured_opening`]
/// still takes it there.
const STRUCTURED_DEFAULT_INSTANCES: usize = 128;
/// The most claim rows [`PreparedSha256Ecdsa::with_dense_claim_rows`]
/// takes: a 101-bit modulus, the narrowest the security accounting is
/// sized for (the rest of the budget is ground).
const MAX_DENSE_CLAIM_LOG_ROWS: usize = 26;
/// Every modulus [`PreparedSha256Ecdsa::modulus_bits`] can draw.
pub(crate) const MODULUS_RANGE: core::ops::Range<u128> =
    (1u128 << (126 - MAX_DENSE_CLAIM_LOG_ROWS))..(1u128 << SPLIT_MODULUS_BITS);

/// Which original circuit rows participate in the outer sumcheck.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OuterMode {
    Split,
    AllRows,
}

/// Public values use fixed-width big-endian encodings. The message is a witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sha256EcdsaStatement {
    pub log_compressions: u8,
    pub qx: [u8; 32],
    pub qy: [u8; 32],
    pub r: [u8; 32],
    pub s: [u8; 32],
}

impl Sha256EcdsaStatement {
    pub fn message_bytes(&self) -> Result<usize, super::Sha256EcdsaError> {
        if !(3..=16).contains(&self.log_compressions) {
            return Err(error("compression exponent must be in 3..=16"));
        }
        Ok(64 * ((1usize << self.log_compressions) - 1))
    }
    pub(crate) fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![self.log_compressions];
        for word in [&self.qx, &self.qy, &self.r, &self.s] {
            bytes.extend_from_slice(word);
        }
        bytes
    }
    pub(crate) fn bit(&self, bit: usize) -> bool {
        let words = [&self.qx, &self.qy, &self.r, &self.s];
        words[bit / 256][31 - (bit % 256) / 8] >> (bit % 8) & 1 != 0
    }
}

/// Interns matrix coefficients into the shared table, first seen first.
#[derive(Default)]
struct Interner {
    table: IntegerTable,
    index: HashMap<Vec<u64>, u32>,
}

impl Interner {
    fn intern(&mut self, matrix: &CsrMatrix<IntegerTable>, coefficient: usize) -> u32 {
        let words = &matrix.coefficients()[coefficient];
        if let Some(&k) = self.index.get(words) {
            return k;
        }
        let k = u32::try_from(self.table.len()).expect("coefficient table fits u32");
        matrix
            .coefficients()
            .copy_row_to(coefficient, &mut self.table);
        self.index.insert(words.to_vec(), k);
        k
    }
    fn rows(&mut self, matrix: &CsrMatrix<IntegerTable>) -> CsrMatrix<Box<[u32]>, u32> {
        let mut builder = CsrBuilder::<Vec<u32>, u32>::new(Vec::new());
        for row in matrix.rows() {
            builder
                .push_row(
                    row.indices()
                        .iter()
                        .zip(row.entry_range())
                        .map(|(&column, entry)| (column, self.intern(matrix, entry))),
                )
                .expect("canonical compact circuit rows");
        }
        let matrix = builder
            .finish(matrix.column_count())
            .expect("allocated columns");
        matrix
            .map_coefficients(Vec::into_boxed_slice)
            .expect("unchanged entry count")
    }
}

/// Interleave A/B/C rows before CSC conversion so encoded slots remain sorted.
fn tail_columns(
    columns: usize,
    matrices: [&CsrMatrix<Box<[u32]>, u32>; 3],
) -> Result<CscMatrix<Box<[u32]>, u32>, super::Sha256EcdsaError> {
    CscMatrix::try_from_row_source(3 * matrices[0].row_count(), columns, |slot| {
        matrices[slot % 3].row(slot / 3).unwrap()
    })
    .map_err(|_| error("invalid compact P-256 tail matrix"))
}

pub(crate) struct LocalRelation {
    /// The ECDSA verifier this relation runs after the SHA-256 chain.
    pub circuit: EcdsaCircuit,
    pub sha_local: PreparedVirtualMap,
    pub sha_prev: PreparedVirtualMap,
    pub sha_first: PreparedVirtualMap,
    pub sha_c: CsrMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>,
    pub sha_output: [usize; 256],
    pub p_map: PreparedVirtualMap,
    pub a: CsrMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>,
    pub b: CsrMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>,
    pub c: CsrMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>,
    /// The distinct integer coefficients of `sha_c`, `a`, `b` and `c`.
    pub coefficients: Arc<IntegerTable>,
    /// `a`, `b`, `c` column by column over the P-256 assignment tail.
    pub tail: CscMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>,
    /// The P-256 circuit's Z-side linear arithmetic as a reverse-mode tape:
    /// `r · (A + xB + x²C)` over every tail column by one pass over the
    /// circuit's DAG (97,986 edges) instead of the 4.2M expanded entries.
    pub tape: WengertTape,
    pub nonlinear: Vec<usize>,
    pub linear: Vec<usize>,
    pub public_h: [usize; 1024],
    pub digest: [u8; 32],
    pub defect_bits: u32,
}

impl LocalRelation {
    /// Number of P-256 rows (shared by `a`, `b` and `c`).
    pub(crate) fn rows(&self) -> usize {
        self.a.row_count()
    }
}

fn bool_map(
    columns: usize,
    rows: Vec<Vec<usize>>,
) -> Result<PreparedVirtualMap, super::Sha256EcdsaError> {
    let rows = rows
        .into_iter()
        .map(|row| row.into_iter().map(|c| (c, true)).collect())
        .collect();
    PreparedVirtualMap::new(CscMatrix::try_from_rows(columns, rows).map_err(error)?).map_err(error)
}

fn build_local(circuit: EcdsaCircuit) -> Result<LocalRelation, super::Sha256EcdsaError> {
    let mut generator = ConstraintGenerator::new(sha256::COMPRESSION_INPUT_BITS);
    let inputs = generator.inputs();
    let outputs = sha256::compression_circuit(&mut generator, &inputs);
    let sha_output = array::from_fn(|i| {
        assert!(!outputs[i].constant() && outputs[i].witnesses().len() == 1);
        // The chained source omits the independent compression's state inputs.
        outputs[i].witnesses().first().copied().unwrap() + 1 - 256
    });
    let sha = generator.into_matrices();
    if sha.m.row_count() != SHA_H
        || sha.c.row_count() != SHA_ROWS
        || sha.a.rows().chain(sha.b.rows()).any(|r| !r.is_empty())
    {
        return Err(error("unexpected SHA compression shape"));
    }
    let mut local = vec![Vec::new(); SHA_H];
    let mut prev = vec![Vec::new(); SHA_H];
    let mut first = vec![Vec::new(); SHA_H];
    for (row, terms) in sha.m.rows().enumerate() {
        let mut parity = false;
        for &column in terms.indices() {
            match column {
                0..=512 => local[row].push(column),
                513..=768 => {
                    let bit = column - 513;
                    prev[row].push(sha_output[bit]);
                    parity ^= sha256::INITIAL_STATE[bit / 32] >> (bit % 32) & 1 != 0;
                }
                _ => local[row].push(column - 256),
            }
        }
        if parity {
            first[row].push(0);
        }
    }
    let sha_local = bool_map(SHA_F + 1, local)?;
    let sha_prev = bool_map(SHA_F + 1, prev)?;
    let sha_first = bool_map(SHA_F + 1, first)?;
    let mut interner = Interner::default();
    let sha_c = interner.rows(&sha.c);
    drop(sha);

    let mut generator = ConstraintGenerator::new(circuit.input_bits());
    let inputs: Vec<_> = (0..circuit.input_bits())
        .map(|index| generator.input(index))
        .collect();
    circuit.build(&mut generator, &inputs);
    let p = generator.into_matrices();
    let mut public_h = [usize::MAX; 1024];
    for (h, row) in p.m.rows().enumerate() {
        if let [source] = row.indices() {
            if (257..1281).contains(source) && public_h[*source - 257] == usize::MAX {
                public_h[*source - 257] = h;
            }
        }
    }
    if public_h.contains(&usize::MAX) {
        return Err(error("public ECDSA inputs have no direct lifts"));
    }
    let p_map = bool_map(
        p.m.column_count(),
        p.m.rows().map(|r| r.indices().to_vec()).collect(),
    )?;
    let a = interner.rows(&p.a);
    let b = interner.rows(&p.b);
    let c = interner.rows(&p.c);
    let tail = tail_columns(p.m.row_count(), [&a, &b, &c])?;
    drop(p);
    let mut tape_generator = WengertGenerator::new(circuit.input_bits());
    let tape_inputs = tape_generator.take_inputs();
    circuit.build(&mut tape_generator, &tape_inputs);
    let tape = tape_generator.finish();
    if tape.row_count() != a.row_count() || tape.column_count() != tail.column_count() {
        return Err(error(
            "P-256 tape shape disagrees with the constraint matrices",
        ));
    }
    let coefficients = Arc::new(interner.table);
    let attach = |matrix: CsrMatrix<Box<[u32]>, u32>| {
        matrix
            .map_coefficients(|indices| {
                IndexedCoefficients::new(Arc::clone(&coefficients), indices.into_vec())
                    .expect("interned coefficients")
            })
            .expect("unchanged entry count")
    };
    let sha_c = attach(sha_c);
    let a = attach(a);
    let b = attach(b);
    let c = attach(c);
    let tail = tail
        .map_coefficients(|indices| {
            IndexedCoefficients::new(Arc::clone(&coefficients), indices.into_vec())
                .expect("interned coefficients")
        })
        .expect("unchanged entry count");
    let (linear, nonlinear): (Vec<_>, Vec<_>) = (0..a.row_count())
        .partition(|&i| a.row(i).unwrap().is_empty() || b.row(i).unwrap().is_empty());
    // P-256 declares at most nine signed limbs. One extra limb covers a
    // row with fewer than 2^64 terms; the product of two row norms plus C
    // fits 21 limbs. These public bounds never depend on witness magnitudes.
    if coefficients.max_limbs() > 9 {
        return Err(error("P-256 coefficient declaration exceeds nine limbs"));
    }
    let magnitudes: Vec<Uint<10>> = coefficients
        .iter()
        .map(|words| {
            ZRef::from_twos_complement_words(words)
                .checked_resize_ct::<9>()
                .value()
                .unsigned_abs()
                .zero_extend()
        })
        .collect();
    let norm =
        |rows: &CsrMatrix<IndexedCoefficients<Arc<IntegerTable>>, u32>, r: usize| -> Uint<10> {
            rows.row(r)
                .unwrap()
                .indexed_entries()
                .fold(Uint::ZERO, |sum, (_, k)| sum.wrapping_add(&magnitudes[k]))
        };
    let mut bound = Uint::<21>::ONE;
    for r in 0..sha_c.row_count() {
        let candidate = norm(&sha_c, r).zero_extend::<21>();
        if bound.ct_lt(&candidate).declassify() {
            bound = candidate;
        }
    }
    // The assignment is Boolean, so the public coefficient 1-norm bounds
    // every row operand, including malformed witnesses. Retaining this check
    // lets the borrowed outer rows use five signed limbs for A/B without
    // inspecting their private magnitudes or allocating narrowed tables.
    let outer_ab_limit = Uint::<10>::from_words([0, 0, 0, 0, 1 << 63, 0, 0, 0, 0, 0]);
    for i in 0..a.row_count() {
        let a_norm = norm(&a, i);
        let b_norm = norm(&b, i);
        if !(a_norm.ct_lt(&outer_ab_limit) & b_norm.ct_lt(&outer_ab_limit)).declassify() {
            return Err(error("P-256 A/B row bound exceeds five signed limbs"));
        }
        let product = IntegerOps.mul_wide(&a_norm, &b_norm);
        let candidate = product
            .checked_resize_ct::<21>()
            .value()
            .wrapping_add(&norm(&c, i).zero_extend());
        if bound.ct_lt(&candidate).declassify() {
            bound = candidate;
        }
    }
    let defect_bits = bound
        .as_words()
        .iter()
        .enumerate()
        .rev()
        .find(|(_, word)| **word != 0)
        .map_or(0, |(i, word)| (64 * i) as u32 + 64 - word.leading_zeros());
    // The digest binds each declared signed width and every encoded limb.
    let signed_bytes: Vec<Vec<u8>> = coefficients
        .iter()
        .map(|words| words.iter().flat_map(|word| word.to_le_bytes()).collect())
        .collect();
    let mut hash = blake3::Hasher::new();
    hash.update(b"bitz/sha256-ecdsa/local-relation/v2");
    for map in [&sha_local, &sha_prev, &sha_first, &p_map] {
        hash.update(&map.digest());
    }
    let mut buffer = Vec::new();
    for matrix in [&sha_c, &a, &b, &c] {
        hash.update(&(matrix.row_count() as u64).to_le_bytes());
        for r in 0..matrix.row_count() {
            buffer.clear();
            buffer.extend_from_slice(
                &((matrix.row_offsets()[r + 1] - matrix.row_offsets()[r]) as u64).to_le_bytes(),
            );
            for (column, k) in matrix.row(r).unwrap().indexed_entries() {
                buffer.extend_from_slice(&(column as u64).to_le_bytes());
                buffer.extend_from_slice(&(signed_bytes[k].len() as u64).to_le_bytes());
                buffer.extend_from_slice(&signed_bytes[k]);
            }
            hash.update(&buffer);
        }
    }
    Ok(LocalRelation {
        circuit,
        sha_local,
        sha_prev,
        sha_first,
        sha_c,
        sha_output,
        p_map,
        a,
        b,
        c,
        coefficients,
        tail,
        tape,
        nonlinear,
        linear,
        public_h,
        digest: *hash.finalize().as_bytes(),
        defect_bits,
    })
}

/// One implicit chained SHA map followed by a compact P-256 map.
pub struct Sha256EcdsaMap {
    pub(crate) local: Arc<LocalRelation>,
    pub(crate) last: PreparedVirtualMap,
    pub(crate) n: usize,
    pub(crate) h_offset: usize,
    pub(crate) f_offset: usize,
    aliases: [usize; P_INPUT_ALIAS],
    rows: usize,
    cols: usize,
    nnz: usize,
    digest: [u8; 32],
}

impl Sha256EcdsaMap {
    pub(crate) fn p_source(&self, column: usize) -> usize {
        match column {
            0 => 0,
            1..=256 => {
                let digest_bit = column - 1;
                let bit = (7 - digest_bit / 32) * 32 + digest_bit % 32;
                (self.n - 1) * SHA_F + self.local.sha_output[bit]
            }
            _ => self.f_offset + column - P_INPUT_ALIAS,
        }
    }
}

impl VirtualMap for Sha256EcdsaMap {
    type ColumnRows<'a> = std::vec::IntoIter<usize>;
    fn rows(&self) -> usize {
        self.rows
    }
    fn cols(&self) -> usize {
        self.cols
    }
    fn nnz(&self) -> usize {
        self.nnz
    }
    fn digest(&self) -> [u8; 32] {
        self.digest
    }
    fn is_identity(&self) -> bool {
        false
    }
    fn chained_packed_source(&self) -> Option<ChainedPackedSourceParts<'_>> {
        Some(ChainedPackedSourceParts {
            local: &self.local.sha_local,
            prev: &self.local.sha_prev,
            first: &self.local.sha_first,
            last: &self.last,
            instances: self.n,
        })
    }
    fn chained_packed_source_tail(&self) -> Option<ChainedSourceTail<'_>> {
        Some(ChainedSourceTail {
            map: &self.local.p_map,
            row_offset: self.h_offset,
            source_offset: self.f_offset,
            aliases: &self.aliases,
        })
    }
    /// The transposition of [`Self::column_rows`] summed over every incidence
    /// (pairs cancel by themselves in characteristic 2), instance by instance
    /// on the thread pool. Instance `i`'s local row `r` is derived cell
    /// `i + n·r`; its weight is formed once per row, and each committed cell
    /// adds the weights of the rows reading it.
    fn transpose_weights(&self, row_w: &[field::Gf128], col_w: &[field::Gf128], t: usize, cells: usize) -> Option<Vec<field::Gf128>> {
        use field::Gf128 as Gf;
        let n = self.n;
        let derived = row_w.len().checked_mul(col_w.len())?;
        if row_w.len() != 1 << t || derived < self.rows || cells < self.cols || n == 0 {
            return None;
        }
        let mask = (1usize << t) - 1;
        let weight = |d: usize| row_w[d & mask] * col_w[d >> t];
        let local = &self.local;
        fn rows_of(map: &PreparedVirtualMap, c: usize) -> &[usize] {
            map.matrix().column_rows(c).unwrap_or(&[])
        }
        let local_weights = |i: usize, out: &mut Vec<Gf>| {
            out.clear();
            out.extend((0..SHA_H).map(|r| weight(i + n * r)));
        };
        let mut out = vec![Gf::ZERO; cells];
        // Instance i's committed cells 1 + i·SHA_F + (c − 1): its own local
        // rows and instance i + 1's previous-state rows.
        #[cfg(feature = "parallel")]
        let threads = rayon::current_num_threads();
        #[cfg(not(feature = "parallel"))]
        let threads = 1;
        let chunk = n.div_ceil(4 * threads).max(1);
        let sums = |(k, cells): (usize, &mut [Gf])| -> Gf {
            let start = k * chunk;
            let mut constant = Gf::ZERO;
            let (mut own, mut next) = (Vec::with_capacity(SHA_H), Vec::with_capacity(SHA_H));
            local_weights(start, &mut own);
            for (j, slot) in cells.chunks_mut(SHA_F).enumerate() {
                let i = start + j;
                let has_next = i + 1 < n;
                if has_next {
                    local_weights(i + 1, &mut next);
                }
                for &r in rows_of(&local.sha_local, 0) {
                    constant += own[r];
                }
                for (c, dst) in slot.iter_mut().enumerate() {
                    let mut acc = Gf::ZERO;
                    for &r in rows_of(&local.sha_local, c + 1) {
                        acc += own[r];
                    }
                    if has_next {
                        for &r in rows_of(&local.sha_prev, c + 1) {
                            acc += next[r];
                        }
                    }
                    *dst = acc;
                }
                std::mem::swap(&mut own, &mut next);
            }
            constant
        };
        let blocks = &mut out[1..1 + n * SHA_F];
        #[cfg(feature = "parallel")]
        let constants: Vec<Gf> = {
            use rayon::prelude::*;
            blocks.par_chunks_mut(chunk * SHA_F).enumerate().map(sums).collect()
        };
        #[cfg(not(feature = "parallel"))]
        let constants: Vec<Gf> = blocks.chunks_mut(chunk * SHA_F).enumerate().map(sums).collect();
        let mut constant = constants.into_iter().fold(Gf::ZERO, |a, b| a + b);
        // The first instance's constant rows, the last instance's own map.
        for &r in rows_of(&local.sha_first, 0) {
            constant += weight(n * r);
        }
        let last = n - 1;
        for c in 0..=SHA_F {
            let mut acc = Gf::ZERO;
            for &r in rows_of(&self.last, c) {
                acc += weight(last + n * r);
            }
            if c == 0 {
                constant += acc;
            } else {
                out[1 + last * SHA_F + c - 1] += acc;
            }
        }
        // The ECDSA verifier's rows, onto their aliased sources.
        for c in 0..local.p_map.cols() {
            let rows = rows_of(&local.p_map, c);
            if rows.is_empty() {
                continue;
            }
            let acc = rows.iter().fold(Gf::ZERO, |a, &r| a + weight(self.h_offset + r));
            let source = if c < P_INPUT_ALIAS { self.aliases[c] } else { self.f_offset + c - P_INPUT_ALIAS };
            if source == 0 {
                constant += acc;
            } else {
                out[source] += acc;
            }
        }
        out[0] += constant;
        Some(out)
    }

    fn column_rows(&self, column: usize) -> Option<Self::ColumnRows<'_>> {
        if column >= self.cols {
            return None;
        }
        let mut rows = Vec::new();
        let mut add = |map: &PreparedVirtualMap, c: usize, instance: usize| {
            if let Some(col) = map.matrix().column(c) {
                rows.extend(col.indices().iter().map(|r| instance + self.n * r));
            }
        };
        if column == 0 {
            for i in 0..self.n {
                add(&self.local.sha_local, 0, i);
            }
            add(&self.local.sha_first, 0, 0);
            add(&self.last, 0, self.n - 1);
        } else if column < self.f_offset {
            let instance = (column - 1) / SHA_F;
            let c = (column - 1) % SHA_F + 1;
            add(&self.local.sha_local, c, instance);
            if instance + 1 < self.n {
                add(&self.local.sha_prev, c, instance + 1);
            }
            if instance + 1 == self.n {
                add(&self.last, c, instance);
            }
        }
        let mut add_p = |c: usize| {
            if let Some(col) = self.local.p_map.matrix().column(c) {
                rows.extend(col.indices().iter().map(|r| self.h_offset + r));
            }
        };
        if column == 0 {
            add_p(0);
        } else if column >= self.f_offset {
            add_p(P_INPUT_ALIAS + column - self.f_offset);
        } else if column > (self.n - 1) * SHA_F {
            for c in 1..=256 {
                if self.p_source(c) == column {
                    add_p(c);
                }
            }
        }
        rows.sort_unstable();
        let mut parity = Vec::with_capacity(rows.len());
        for row in rows {
            if parity.last() == Some(&row) {
                parity.pop();
            } else {
                parity.push(row);
            }
        }
        Some(parity.into_iter())
    }
}

/// Prepared public relation. No message or signature is retained here.
pub struct PreparedSha256Ecdsa {
    pub(crate) local: Arc<LocalRelation>,
    pub(crate) map: Sha256EcdsaMap,
    pub(crate) log_n: usize,
    pub(crate) mode: OuterMode,
    pub(crate) lambda: u32,
    pub(crate) h_layout: IntegerMatrixLayout,
    pub(crate) f_layout: IntegerMatrixLayout,
    pub(crate) ligerito: crate::ligerito_flock::ResolvedLigerito,
    /// The structured bitz opening's block geometry, committed layout and
    /// Ligerito configuration for that layout; `None` when the map has no
    /// chained structure the scheme can use (then the dense virtual opening).
    pub(crate) bitz: Option<BitZChained>,
    /// How the dense opening sends its column folds.
    pub(crate) dense_opening: DenseOpening,
    /// The structured opening's grids take `2^{14 + this}` rows
    /// ([`PreparedSha256Ecdsa::with_structured_rows`]).
    pub(crate) structured_extra_rows: usize,
    /// The projection modulus is drawn from `[2^125, 2^126)` and the opening
    /// takes its row weights in halves ([`crate::bitz::split`]); see
    /// [`PreparedSha256Ecdsa::with_split_modulus`].
    pub(crate) split_modulus: bool,
    /// Strategy 2 of the paper's §B.3: the projection modulus `q_1` is drawn
    /// from `[2^125, 2^126)` and the opening's Round 1 lifts the terminal
    /// claim to the integers and re-projects it to a prime `q_2` below the
    /// opening's no-wrap bound; see
    /// [`PreparedSha256Ecdsa::with_reduced_modulus`].
    pub(crate) reduce_modulus: bool,
}

/// How the dense (virtual) BitZ opening carries its `2^s` column folds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenseOpening {
    /// As shipped: the integer folds are proof messages.
    Folds,
    /// BitZ logarithmic ([`crate::bitz::logarithmic`]): the folds' bits are
    /// committed under `mu_ladder` and opened with the sources in one merged
    /// Ligerito run; `a` is the recursive split (`None`: the default).
    Log {
        mu_ladder: crate::bitz::logarithmic::MuLadder,
        a: Option<usize>,
        /// The fold commitment's floor (`None`: the ladder's default).
        min_mu_log_bits: Option<usize>,
    },
}

/// What the bitz opener needs beyond the relation:
/// the sources committed in the block layout of [`crate::bitz::chained`].
#[derive(Clone, Debug)]
pub(crate) struct BitZChained {
    pub geometry: crate::bitz::chained::ChainedGeometry,
    pub layout: IntegerMatrixLayout,
    pub ligerito: crate::ligerito_flock::ResolvedLigerito,
}

impl PreparedSha256Ecdsa {
    /// The Ligerito ladder that commits and opens the sources, and that the
    /// security accounting, Round 0 and the statement binding use: the
    /// structured bitz opening's block-layout ladder when one was
    /// prepared, else the native `f_layout` one.
    pub fn ligerito_configuration(&self) -> &crate::ligerito_flock::ResolvedLigerito {
        if let Some(chained) = &self.bitz {
            return &chained.ligerito;
        }
        &self.ligerito
    }

    /// The structured bitz opening's geometry for this map, with the
    /// scheme's Ligerito ladder resolved for the block-layout commitment
    /// (the same size as the derived grid: `2^(h_bits)` cells).
    fn chained_geometry(&self) -> Result<BitZChained, super::Sha256EcdsaError> {
        use crate::bitz::chained::{ChainedGeometry, LOG_ROWS};
        let parts = self
            .map
            .chained_packed_source()
            .ok_or_else(|| error("the map exposes no chained structure"))?;
        let tail = self
            .map
            .chained_packed_source_tail()
            .ok_or_else(|| error("the map exposes no tail"))?;
        let native_bits = self.h_layout.row_vars + self.h_layout.col_vars;
        let mut geometry = ChainedGeometry::new(&parts, &tail, native_bits)
            .map_err(|e| error(format!("chained geometry: {e:?}")))?;
        if self.structured_extra_rows > 0 {
            geometry = geometry
                .with_extra_rows(self.structured_extra_rows, &tail)
                .map_err(|e| error(format!("chained geometry: {e:?}")))?;
        }
        let layout = IntegerMatrixLayout {
            row_vars: geometry.log_rows(),
            col_vars: native_bits - geometry.log_rows(),
        };
        // The same ladder selection as the native commitment's, resolved for
        // the block layout's size.
        let ligerito = self
            .ligerito
            .selection()
            .resolve(native_bits - 7, self.lambda as usize)
            .map_err(error)?;
        Ok(BitZChained {
            geometry,
            layout,
            ligerito,
        })
    }

    pub fn with_ligerito(
        mut self,
        selection: crate::ligerito_flock::LigeritoSelection,
    ) -> Result<Self, super::Sha256EcdsaError> {
        self.ligerito = selection
            .resolve(
                self.f_layout.row_vars + self.f_layout.col_vars - 7,
                self.lambda as usize,
            )
            .map_err(error)?;
        if self.bitz.is_some() {
            // Keep the structured opener's ladder on the same selection.
            self.bitz = Some(self.chained_geometry()?);
        }
        self.security()?;
        Ok(self)
    }

    /// Bit length `b` of the projection modulus, drawn from `[2^(b-1), 2^b)`:
    /// the widest such interval, up to 113 bits, in which every `q` keeps the
    /// opening's integer folds below the generator's order,
    /// `(2^t + 1)(q - 1) < 2^128 - 1` for `2^t` claim rows, i.e. `b = 127 - t`.
    pub(crate) fn modulus_bits(&self) -> u32 {
        if self.split_modulus || self.reduce_modulus {
            return SPLIT_MODULUS_BITS;
        }
        let t = match &self.bitz {
            Some(chained) => chained.layout.row_vars,
            None => self.h_layout.row_vars,
        };
        MAX_MODULUS_BITS.min(127 - t as u32)
    }

    /// Opens the terminal claim with BitZ logarithmic (one merged Ligerito
    /// run, `mu_ladder` an explicit `lad:` ladder), through the structured
    /// opening's transpose where the relation takes it and the dense one's
    /// otherwise.
    pub fn with_log_opening(
        mut self,
        mu_ladder: crate::bitz::logarithmic::MuLadder,
        a: Option<usize>,
    ) -> Result<Self, super::Sha256EcdsaError> {
        if self.split_modulus || self.reduce_modulus {
            return Err(error("BitZ logarithmic does not take a split or reduced modulus"));
        }
        self.dense_opening = DenseOpening::Log { mu_ladder, a, min_mu_log_bits: None };
        Ok(self)
    }

    /// [`Self::with_log_opening`] with the fold commitment's floor set.
    pub fn with_log_floor(mut self, min_mu_log_bits: usize) -> Result<Self, super::Sha256EcdsaError> {
        let DenseOpening::Log { mu_ladder, a, .. } = self.dense_opening else {
            return Err(error("the fold commitment's floor needs the logarithmic opening"));
        };
        self.dense_opening = DenseOpening::Log { mu_ladder, a, min_mu_log_bits: Some(min_mu_log_bits) };
        Ok(self)
    }

    /// Re-splits the dense opening's claim grid at `rows` row variables
    /// (the projection modulus follows, see [`Self::modulus_bits`]: past 17
    /// rows it narrows below 110 bits and the security accounting grinds the
    /// difference): at least the packing width, at most 26 (`q < 2^101`) and
    /// one below the grid. Refused on the structured opening, whose grid is
    /// fixed.
    pub fn with_dense_claim_rows(mut self, rows: usize) -> Result<Self, super::Sha256EcdsaError> {
        if self.bitz.is_some() {
            return Err(error("the structured opening's claim grid is fixed"));
        }
        let bits = self.h_layout.row_vars + self.h_layout.col_vars;
        if !(7..=MAX_DENSE_CLAIM_LOG_ROWS).contains(&rows) || rows >= bits {
            return Err(error(format!("claim rows {rows} outside 7..={MAX_DENSE_CLAIM_LOG_ROWS} for a 2^{bits} grid")));
        }
        self.h_layout = IntegerMatrixLayout { row_vars: rows, col_vars: bits - rows };
        Ok(self)
    }

    /// Gives the structured opening's grids `2^rows` rows (at least 14): the
    /// top `rows − 14` instance bits move into the row index, the projection
    /// modulus narrows to `q < 2^{127 − rows}` and the claim sends
    /// `2^{bits − rows}` column folds. Refused on the dense opening.
    pub fn with_structured_rows(mut self, rows: usize) -> Result<Self, super::Sha256EcdsaError> {
        if self.bitz.is_none() {
            return Err(error("the dense opening has no structured grid"));
        }
        let base = crate::bitz::chained::LOG_ROWS;
        let extra = rows
            .checked_sub(base)
            .ok_or_else(|| error(format!("structured rows {rows} below {base}")))?;
        // The narrowest modulus the codec admits ([`MODULUS_RANGE`]).
        if rows > MAX_DENSE_CLAIM_LOG_ROWS {
            return Err(error(format!("structured rows {rows} above {MAX_DENSE_CLAIM_LOG_ROWS}")));
        }
        self.structured_extra_rows = extra;
        self.bitz = Some(self.chained_geometry()?);
        Ok(self)
    }

    /// Whether the terminal claim takes the dense (virtual) opening.
    pub fn uses_dense_opening(&self) -> bool {
        self.bitz.is_none()
    }

    /// Draws the projection modulus from `[2^125, 2^126)` instead of the
    /// widest interval one fold carries, and opens the terminal claim with
    /// its row weights in halves ([`crate::bitz::split`]): two folds per
    /// column of a block-diagonal grid. The wider prime pool and field take
    /// the Spartan side's challenge terms past 128 bits with at most a few
    /// bits of grinding, and the dense claim grid keeps `2^17` rows at any
    /// target (the modulus no longer depends on it). Refused with BitZ
    /// logarithmic.
    pub fn with_split_modulus(mut self) -> Result<Self, super::Sha256EcdsaError> {
        if matches!(self.dense_opening, DenseOpening::Log { .. }) {
            return Err(error("BitZ logarithmic does not take a split modulus"));
        }
        if self.reduce_modulus {
            return Err(error("a split modulus excludes Round 1's reduction"));
        }
        self.split_modulus = true;
        if self.bitz.is_none() {
            let bits = self.h_layout.row_vars + self.h_layout.col_vars;
            let t = bits.min(DENSE_CLAIM_LOG_ROWS);
            self.h_layout = IntegerMatrixLayout {
                row_vars: t,
                col_vars: bits - t,
            };
        }
        self.security()?;
        Ok(self)
    }

    /// Whether [`Self::with_split_modulus`] is on.
    pub fn split_modulus(&self) -> bool {
        self.split_modulus
    }

    /// Strategy 2 of the paper's §B.3: draws the projection modulus `q_1`
    /// from `[2^125, 2^126)`, so the Spartan side's challenge terms clear 128
    /// bits with a few bits of grinding, and runs the opening's Round 1
    /// (Construction 3.4): the prover sends the terminal claim's value `T`
    /// over the integers (row and column weights lifted to `[0, q_1)`), the
    /// verifier checks `0 <= T <= cells·(q_1 − 1)^2` and `T ≡ target (mod
    /// q_1)`, and after a grinding boundary both draw `q_2` from
    /// [`Self::round1_interval`] and open the claim reduced mod `q_2` with one
    /// batch of grand products. Refused with BitZ logarithmic or a split
    /// modulus.
    pub fn with_reduced_modulus(mut self) -> Result<Self, super::Sha256EcdsaError> {
        if matches!(self.dense_opening, DenseOpening::Log { .. }) {
            return Err(error("BitZ logarithmic does not take a reduced modulus"));
        }
        if self.split_modulus {
            return Err(error("a reduced modulus excludes the split one"));
        }
        self.reduce_modulus = true;
        self.security()?;
        Ok(self)
    }

    /// Whether [`Self::with_reduced_modulus`] is on.
    pub fn reduce_modulus(&self) -> bool {
        self.reduce_modulus
    }

    /// Row variables `t` of the opening's claim grid.
    pub(crate) fn opening_rows(&self) -> usize {
        match &self.bitz {
            Some(chained) => chained.layout.row_vars,
            None => self.h_layout.row_vars,
        }
    }

    /// Row and column variables of the opening's claim grid.
    pub(crate) fn opening_claim_bits(&self) -> usize {
        match &self.bitz {
            Some(chained) => chained.layout.row_vars + chained.layout.col_vars,
            None => self.h_layout.row_vars + self.h_layout.col_vars,
        }
    }

    /// Round 1's prime interval under [`Self::with_reduced_modulus`]:
    /// `[2^{b−8}, q_max]`, where `q_max` is the largest `q` with
    /// `(q − 1)(2^t + 1) <= 2^128 − 2` (the opening's fold gate for `2^t`
    /// claim rows, so every fold stays below the generator's order) and `b`
    /// its bit length. Not dyadic: the pool reaches the gate itself, about
    /// `2^{128 − t}` (`q_max < 2^114` for 14 rows).
    pub(crate) fn round1_interval(&self) -> (u128, u128) {
        let t = self.opening_rows() as u32;
        let max = (u128::MAX - 1) / ((1u128 << t) + 1) + 1;
        let bits = 128 - max.leading_zeros();
        (1u128 << (bits - 8), max)
    }

    /// The projection modulus's bit width `b` (`q ∈ [2^{b−1}, 2^b)`).
    pub fn projection_bits(&self) -> u32 {
        self.modulus_bits()
    }

    /// Takes the structured opening ([`crate::bitz::chained`]) where the
    /// relation defaults to the dense one (more than 128 compressions). Its
    /// verifier derives the transposed weights from one compression's local
    /// maps (a short sum of tensors) instead of walking the whole map; its
    /// grid keeps `2^14` rows, so the proof carries `2^{bits − 14}` column
    /// folds unless the opening is logarithmic.
    pub fn with_structured_opening(mut self) -> Result<Self, super::Sha256EcdsaError> {
        if self.bitz.is_some() {
            return Ok(self);
        }
        // The native claim grid the default structured relation keeps.
        let bits = self.h_layout.row_vars + self.h_layout.col_vars;
        let t = bits.div_ceil(2).min(13);
        self.h_layout = IntegerMatrixLayout {
            row_vars: t,
            col_vars: bits - t,
        };
        self.bitz = Some(self.chained_geometry()?);
        Ok(self)
    }

    /// The ECDSA verifier circuit this relation was prepared for.
    pub fn circuit(&self) -> EcdsaCircuit {
        self.local.circuit
    }
    pub fn compressions(&self) -> usize {
        self.map.n
    }
    pub fn message_bytes(&self) -> usize {
        64 * (self.compressions() - 1)
    }
    pub fn nonlinear_rows(&self) -> usize {
        self.local.nonlinear.len()
    }
    /// Original rows entering the outer sumcheck in the selected mode.
    pub fn outer_rows(&self) -> usize {
        match self.mode {
            OuterMode::Split => self.local.nonlinear.len(),
            OuterMode::AllRows => SHA_ROWS * self.compressions() + self.local.rows(),
        }
    }
    /// Allocated outer table slots, including layout and power-of-two padding.
    pub fn outer_domain_size(&self) -> usize {
        1 << self.outer_sumcheck_num_vars()
    }
    pub(super) fn outer_sumcheck_num_vars(&self) -> usize {
        let rows = match self.mode {
            OuterMode::Split => self.local.nonlinear.len(),
            OuterMode::AllRows => 256 * self.compressions() + self.local.rows(),
        };
        rows.next_power_of_two().ilog2() as usize
    }
    pub fn linear_rows(&self) -> usize {
        self.compressions() * SHA_ROWS + self.local.linear.len() + 1025
    }
    pub fn live_assignment_bits(&self) -> usize {
        self.map.h_offset + self.local.p_map.rows()
    }
    pub fn live_source_bits(&self) -> usize {
        self.map.f_offset + self.local.p_map.cols() - P_INPUT_ALIAS
    }
    pub fn assignment_params(&self) -> &IntegerMatrixLayout {
        &self.h_layout
    }
    pub fn source_params(&self) -> &IntegerMatrixLayout {
        &self.f_layout
    }
    pub fn map(&self) -> &impl VirtualMap {
        &self.map
    }
    pub fn security_target(&self) -> u32 {
        self.lambda
    }
    pub fn outer_mode(&self) -> OuterMode {
        self.mode
    }
    pub(crate) fn padding(&self) -> [u32; 16] {
        padding(self.compressions())
    }
    pub(crate) fn linear_vars(&self) -> usize {
        (256 * self.compressions() + self.local.linear.len() + 1025)
            .next_power_of_two()
            .ilog2() as usize
    }
}

pub(crate) fn padding(n: usize) -> [u32; 16] {
    let mut words = [0u32; 16];
    words[0] = 0x8000_0000;
    let bits = ((n - 1) * 512) as u64;
    words[14] = (bits >> 32) as u32;
    words[15] = bits as u32;
    words
}

/// The paper's relation: the SHA-256 chain followed by the P-256 verifier.
pub fn prepare_sha256_ecdsa(
    log_compressions: usize,
    lambda: u32,
    mode: OuterMode,
) -> Result<PreparedSha256Ecdsa, super::Sha256EcdsaError> {
    prepare_sha256_ecdsa_on(EcdsaCircuit::P256Paper, log_compressions, lambda, mode)
}

/// The SHA-256 chain followed by the selected ECDSA verifier. Each circuit's
/// local relation is built once per process; the relation digest bound into
/// every transcript covers the circuit's matrices, so a proof for one circuit
/// never verifies under another.
pub fn prepare_sha256_ecdsa_on(
    circuit: EcdsaCircuit,
    log_compressions: usize,
    lambda: u32,
    mode: OuterMode,
) -> Result<PreparedSha256Ecdsa, super::Sha256EcdsaError> {
    if !(3..=16).contains(&log_compressions) || ![100, 128].contains(&lambda) {
        return Err(error("expected exponent 3..=16 and security 100 or 128"));
    }
    static LOCALS: [OnceLock<std::result::Result<Arc<LocalRelation>, String>>; 2] =
        [const { OnceLock::new() }; 2];
    let slot = EcdsaCircuit::ALL
        .iter()
        .position(|c| *c == circuit)
        .expect("every circuit has a cache slot");
    let local = LOCALS[slot]
        .get_or_init(|| {
            build_local(circuit)
                .map(Arc::new)
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(error)?
        .clone();
    let n = 1usize << log_compressions;
    let h_offset = SHA_H * n;
    let f_offset = 1 + SHA_F * n;
    let h_bits = (h_offset + local.p_map.rows()).next_power_of_two().ilog2() as usize;
    let f_bits = (f_offset + local.p_map.cols() - P_INPUT_ALIAS)
        .next_power_of_two()
        .ilog2() as usize;
    let params = |bits: usize| {
        let t = bits.div_ceil(2).min(13);
        IntegerMatrixLayout {
            row_vars: t,
            col_vars: bits - t,
        }
    };
    // At the final block cancel its source block inputs and replace them by
    // the mandated padding bits, using the shared source-one coordinate.
    let mut last = vec![Vec::new(); SHA_H];
    let pad = padding(n);
    let mut canceled = 0;
    for bit in 0..512 {
        for &row in local.sha_local.matrix().column(bit + 1).unwrap().indices() {
            last[row].push(bit + 1);
            canceled += 1;
            if pad[bit / 32] >> (bit % 32) & 1 != 0 {
                last[row].push(0);
            }
        }
    }
    for row in &mut last {
        row.sort_unstable();
        let mut out = Vec::new();
        for &c in row.iter() {
            if out.last() == Some(&c) {
                out.pop();
            } else {
                out.push(c);
            }
        }
        *row = out;
    }
    let last = bool_map(SHA_F + 1, last)?;
    let nnz = n * local.sha_local.nnz()
        + (n - 1) * local.sha_prev.nnz()
        + local.sha_first.nnz()
        + last.nnz()
        + local.p_map.nnz()
        - 2 * canceled;
    let mut hash = blake3::Hasher::new();
    hash.update(b"bitz/sha256-ecdsa/map/v1");
    hash.update(&local.digest);
    hash.update(&last.digest());
    hash.update(&(n as u64).to_le_bytes());
    let h_layout = params(h_bits);
    let f_layout = params(f_bits);
    let mut map = Sha256EcdsaMap {
        local: local.clone(),
        last,
        n,
        h_offset,
        f_offset,
        aliases: [0; P_INPUT_ALIAS],
        rows: h_layout.cells(),
        cols: f_layout.cells(),
        nnz,
        digest: *hash.finalize().as_bytes(),
    };
    map.aliases = array::from_fn(|c| map.p_source(c));
    let mut prepared = PreparedSha256Ecdsa {
        local,
        map,
        log_n: log_compressions,
        mode,
        lambda,
        h_layout,
        f_layout,
        ligerito: crate::ligerito_flock::LigeritoSelection::for_target(lambda as usize)
            .resolve(f_bits - 7, lambda as usize)
            .map_err(error)?,
        bitz: None,
        dense_opening: DenseOpening::Folds,
        structured_extra_rows: 0,
        split_modulus: false,
        reduce_modulus: false,
    };
    prepared.bitz = match prepared.chained_geometry() {
        Ok(chained) if chained.geometry.instances <= STRUCTURED_DEFAULT_INSTANCES => Some(chained),
        Ok(_) => None,
        Err(error) => {
            tracing::debug!("no structured opening for this map ({error}); using dense opening");
            None
        }
    };
    if prepared.bitz.is_none() {
        let rows = if lambda <= 100 {
            DENSE_CLAIM_LOG_ROWS
        } else {
            127 - MAX_MODULUS_BITS as usize
        };
        let t = h_bits.min(rows);
        prepared.h_layout = IntegerMatrixLayout {
            row_vars: t,
            col_vars: h_bits - t,
        };
    }
    Ok(prepared)
}
