//! The committed bits regrouped once for the table-driven levels, and the
//! table indices read off them.
//!
//! With `H = t − 4`, every table index the levels below the materialised
//! ones use is a set of bits of one column at rows `y + w·2^H` (`y < 2^H`,
//! `w < 16`): level `ell`'s 8-bit patterns (its JIT round and fold, and
//! level 4's products for `ell = 3`) are eight of those sixteen bits, and
//! each bit round's tuple or pair byte selects among them too (the paired
//! first round reads two adjacent `y`). [`NibbleRows`] stores the sixteen
//! bits of each `(y, column)` as one `u16`, built in one pass over the
//! packed columns (sixteen word loads and two 8×8 block transposes per 64
//! columns), so each pass reads its indices off a sequential stream with a
//! fixed bit selection ([`Selector`]: four 16-entry nibble lookups, 16
//! columns per `TBL`) instead of gathering strided words and transposing
//! them again.
//!
//! Entries keep the transposed column order of the block transposes
//! ([`super::kernels::col_of`]), so every selected block is byte-identical
//! to the one the gather-and-transpose path produces.

use std::mem::MaybeUninit;

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use super::transposed_patterns;
use crate::cfg_chunks_mut;

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
mod x86;

/// The entries from which [`NibbleRows::new`] writes the rows with
/// non-temporal stores (on aarch64): nothing reads them before the whole set
/// is built, and from this size on the next pass finds them in memory rather
/// than in cache anyway, so the stores need not first read the lines they
/// overwrite. Measured on an Apple M5 Pro (6 performance + 12 slower cores),
/// NEON build with plain against non-temporal stores, 1 | 6 | 18 threads:
/// `2^24` entries (n = 28) 4.04 | 1.64 | 0.84 -> 3.78 | 1.34 | 0.69 ms,
/// `2^22` (n = 26) 0.81 | 0.34 | 0.29 -> 0.76 | 0.26 | 0.29, while at `2^20`
/// (n = 24), which stays in cache, one thread took 0.16 ms against 0.11. A
/// wrong value costs speed only.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
const NONTEMPORAL_FROM: usize = 1 << 22;

/// The sixteen bits of each `(y, column)`: entry `(y, g, m)` (at
/// `(y·groups + g)·64 + m`) has, as bit `w`, the bit of column
/// `64g + col_of(m)` at row `y + w·2^H`.
pub(crate) struct NibbleRows {
    data: Vec<u16>,
    groups: usize,
}

impl NibbleRows {
    /// One pass over `packed_cols` (`packed_cols[g][row]`: bit `row` of
    /// columns `64g..64g+63`, `2^t` rows). A row's sixteen words lie `2^H`
    /// apart — at our shapes a multiple of the L1 set stride, so all sixteen
    /// share one set and evict each other before the next row reads the rest
    /// of their lines — so a task takes eight consecutive rows and loads each
    /// line once.
    pub(crate) fn new(t: usize, packed_cols: &[Vec<u64>], groups: usize) -> Self {
        let h = t - 4;
        let block = 8usize.min(1 << h);
        let len = (1usize << h) * groups * 64;
        let mut data: Vec<u16> = Vec::with_capacity(len);
        let spare = &mut data.spare_capacity_mut()[..len];
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let nontemporal = len >= NONTEMPORAL_FROM;
        cfg_chunks_mut!(spare, block * groups * 64)
            .enumerate()
            .for_each(|(i, rows)| {
                let y0 = i * block;
                for g in 0..groups {
                    let col = &packed_cols[g];
                    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
                    if block == 8 {
                        neon::rows8(col, y0, h, rows, groups, g, nontemporal);
                        continue;
                    }
                    rows_generic(col, y0, h, block, rows, groups, g);
                }
            });
        // SAFETY: every row chunk was written in full above.
        unsafe { data.set_len(len) };
        Self { data, groups }
    }

    /// Every column's integer fold `Σ_b exponents[b]·bit(c, b)` (wrapping,
    /// the same `u128`s as [`crate::bitz::fold::fold_columns`]) off the
    /// rows: entry `(y, c)` holds the bits of rows `y + w·2^H`, so for each
    /// `y` two 256-entry tables of subset sums of those rows' exponents
    /// (`w < 8` and `w ≥ 8`) make it two lookups, and every entry is read
    /// once, in order.
    pub(crate) fn column_folds(&self, t: usize, exponents: &[u128], cols: usize) -> Vec<u128> {
        let h = t - 4;
        let rows = 1usize << h;
        let lanes = self.groups * 64;
        assert_eq!(exponents.len(), 1usize << t);
        assert_eq!(self.data.len(), rows * lanes);
        assert!(cols <= lanes);
        // The NEON sums hold fewer than `2^31` rows (`neon::SUM_LOG_ROWS`);
        // the one taller grid, `t = 35`, takes the row-at-a-time sums.
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let acc = if h < neon::SUM_LOG_ROWS {
            neon::column_sums(&self.data, h, lanes, exponents)
        } else {
            self.column_sums(h, lanes, exponents)
        };
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        let acc = self.column_sums(h, lanes, exponents);
        // Entry `64g + m` is column `64g + col_of(m)`.
        let mut folds = vec![0u128; cols];
        for (i, &a) in acc.iter().enumerate() {
            let c = (i & !63) | super::kernels::col_of(i & 63);
            if c < cols {
                folds[c] = a;
            }
        }
        folds
    }

    /// Entry `i`'s sum over the rows of [`NibbleRows::column_folds`], one row
    /// at a time, for any number of rows: the portable path. On aarch64
    /// `neon::column_sums` takes its place below `2^31` rows.
    fn column_sums(&self, h: usize, lanes: usize, exponents: &[u128]) -> Vec<u128> {
        let rows = 1usize << h;
        let fold_rows = |range: std::ops::Range<usize>, acc: &mut [u128]| {
            let mut lo = [0u128; 256];
            let mut hi = [0u128; 256];
            for y in range {
                for v in 1..256usize {
                    let w = v.trailing_zeros() as usize;
                    lo[v] = lo[v & (v - 1)].wrapping_add(exponents[y | (w << h)]);
                    hi[v] = hi[v & (v - 1)].wrapping_add(exponents[y | ((w + 8) << h)]);
                }
                let entries = &self.data[y * lanes..(y + 1) * lanes];
                for (a, &e) in acc.iter_mut().zip(entries) {
                    let sum = lo[(e & 0xFF) as usize].wrapping_add(hi[(e >> 8) as usize]);
                    *a = a.wrapping_add(sum);
                }
            }
        };
        #[cfg(feature = "parallel")]
        let acc = {
            let chunk = rows
                .div_ceil(4 * rayon::current_num_threads().max(1))
                .max(1);
            (0..rows.div_ceil(chunk))
                .into_par_iter()
                .map(|i| {
                    let mut acc = vec![0u128; lanes];
                    fold_rows(i * chunk..((i + 1) * chunk).min(rows), &mut acc);
                    acc
                })
                .reduce(
                    || vec![0u128; lanes],
                    |mut a, b| {
                        for (x, y) in a.iter_mut().zip(b) {
                            *x = x.wrapping_add(y);
                        }
                        a
                    },
                )
        };
        #[cfg(not(feature = "parallel"))]
        let acc = {
            let mut acc = vec![0u128; lanes];
            fold_rows(0..rows, &mut acc);
            acc
        };
        acc
    }

    /// Whether these rows are the ones [`NibbleRows::new`] builds for `2^t`
    /// rows and `groups` column groups.
    pub(crate) fn fits(&self, t: usize, groups: usize) -> bool {
        t >= 4 && self.groups == groups && self.data.len() == (1usize << (t - 4)) * groups * 64
    }

    /// The 64 entries of `(y, g)`.
    #[inline(always)]
    pub(crate) fn block(&self, y: usize, g: usize) -> &[u16; 64] {
        let start = (y * self.groups + g) * 64;
        self.data[start..start + 64].try_into().expect("64 entries")
    }
}

/// Group `g`'s entries of rows `y0..y0 + block` of [`NibbleRows`], written
/// into `rows`, the chunk of those rows (`groups` blocks of 64 entries per
/// row): the generic path, for any number of rows up to eight (on aarch64,
/// eight rows take `neon::rows8`).
#[inline(always)]
fn rows_generic(
    col: &[u64],
    y0: usize,
    h: usize,
    block: usize,
    rows: &mut [MaybeUninit<u16>],
    groups: usize,
    g: usize,
) {
    // lines[w][j]: the word of row y0 + j at nibble position w.
    let mut lines = [[0u64; 8]; 16];
    for (w, line) in lines.iter_mut().enumerate() {
        let start = y0 | (w << h);
        line[..block].copy_from_slice(&col[start..start + block]);
    }
    for j in 0..block {
        let mut lo: [u64; 8] = std::array::from_fn(|w| lines[w][j]);
        let mut hi: [u64; 8] = std::array::from_fn(|w| lines[w + 8][j]);
        let lo = transposed_patterns(&mut lo);
        let hi = transposed_patterns(&mut hi);
        let at = (j * groups + g) * 64;
        interleave_bytes(&lo, &hi, &mut rows[at..at + 64]);
    }
}

/// `out[m] = lo[m] | hi[m] << 8`.
#[inline(always)]
fn interleave_bytes(lo: &[u8; 64], hi: &[u8; 64], out: &mut [MaybeUninit<u16>]) {
    assert_eq!(out.len(), 64);
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    x86::interleave_bytes(lo, hi, out);
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    for m in 0..64 {
        out[m].write(u16::from(lo[m]) | (u16::from(hi[m]) << 8));
    }
}

/// A fixed selection of bits of a [`NibbleRows`] entry into one byte:
/// output bit `k` is entry bit `w_k` for the `(k, w_k)` it was built from,
/// every other output bit zero. Four 16-entry tables, one per entry nibble,
/// ORed.
#[derive(Clone, Copy)]
pub(crate) struct Selector {
    tables: [[u8; 16]; 4],
}

impl Selector {
    pub(crate) fn new(bits: impl IntoIterator<Item = (usize, usize)>) -> Self {
        let mut tables = [[0u8; 16]; 4];
        for (k, w) in bits {
            debug_assert!(k < 8 && w < 16);
            let (nibble, bit) = (w >> 2, w & 3);
            for (x, entry) in tables[nibble].iter_mut().enumerate() {
                if (x >> bit) & 1 == 1 {
                    *entry |= 1 << k;
                }
            }
        }
        Self { tables }
    }

    /// The selection of one entry (the portable path and the reference).
    #[cfg_attr(
        any(
            all(target_arch = "aarch64", target_feature = "neon"),
            all(target_arch = "x86_64", target_feature = "avx2")
        ),
        allow(dead_code)
    )]
    #[inline(always)]
    pub(crate) fn apply(&self, x: u16) -> u8 {
        let x = x as usize;
        self.tables[0][x & 15]
            | self.tables[1][(x >> 4) & 15]
            | self.tables[2][(x >> 8) & 15]
            | self.tables[3][x >> 12]
    }
}

/// `out[i][m] = sel[i]` applied to entry `m` of `block`.
#[inline(always)]
pub(crate) fn select<const K: usize>(
    block: &[u16; 64],
    sel: &[Selector; K],
    out: &mut [[u8; 64]; K],
) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    neon::select(block, sel, out);
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    x86::select(block, sel, out);
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", target_feature = "avx2")
    )))]
    for (s, o) in sel.iter().zip(out.iter_mut()) {
        for m in 0..64 {
            o[m] = s.apply(block[m]);
        }
    }
}

/// The four pair bytes `ll, hh, lh, hl` of a width-4 bit round, with `sel`
/// the selectors of `ll` and `hh` (each its O pattern low and its E pattern
/// high). `lh` is `ll`'s E nibble with `hh`'s O nibble and `hl` the other
/// way round, so those two are merged from the first two by a bit select
/// instead of being selected again: two selections where four were made.
#[inline(always)]
pub(crate) fn select_pairs(block: &[u16; 64], sel: &[Selector; 2], out: &mut [[u8; 64]; 4]) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    neon::select_pairs(block, sel, out);
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    select_pairs_portable(block, sel, out);
}

/// [`select_pairs`] one entry at a time: the portable path (on aarch64
/// `neon::select_pairs`, which the tests compare with it).
#[cfg_attr(
    all(target_arch = "aarch64", target_feature = "neon"),
    allow(dead_code)
)]
#[inline(always)]
pub(super) fn select_pairs_portable(
    block: &[u16; 64],
    sel: &[Selector; 2],
    out: &mut [[u8; 64]; 4],
) {
    let [ll, hh, lh, hl] = out;
    for m in 0..64 {
        ll[m] = sel[0].apply(block[m]);
        hh[m] = sel[1].apply(block[m]);
        lh[m] = (ll[m] & 0xF0) | (hh[m] & 0x0F);
        hl[m] = (hh[m] & 0xF0) | (ll[m] & 0x0F);
    }
}

/// `a`'s selection by `sa` ORed with `b`'s by `sb` (the paired first bit
/// round, whose tuple byte holds two adjacent rows).
#[inline(always)]
pub(crate) fn select_pair(a: &[u16; 64], b: &[u16; 64], sa: &Selector, sb: &Selector) -> [u8; 64] {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        x86::select_pair(a, b, sa, sb)
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    {
        let mut x = [[0u8; 64]; 1];
        let mut y = [[0u8; 64]; 1];
        select(a, core::array::from_ref(sa), &mut x);
        select(b, core::array::from_ref(sb), &mut y);
        let mut out = [0u8; 64];
        for m in 0..64 {
            out[m] = x[0][m] | y[0][m];
        }
        out
    }
}

/// [`select`] with level `ell`'s [`jit_selectors`] `sel`. Level 0's two
/// patterns are the entries' low and high bytes, and level 1's first reads
/// only nibbles 0 and 2 of an entry, its second only 1 and 3, so those
/// levels skip the lookups that give nothing.
#[inline(always)]
pub(crate) fn select_jit(
    ell: usize,
    block: &[u16; 64],
    sel: &[Selector; 2],
    out: &mut [[u8; 64]; 2],
) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        match ell {
            0 => {
                // The bytes are taken without the selectors, so they must be
                // level 0's: the identity on each byte.
                debug_assert!(
                    sel.iter()
                        .zip(&jit_selectors(0))
                        .all(|(a, b)| a.tables == b.tables),
                    "level 0's patterns with other selectors"
                );
                neon::split_bytes(block, out)
            }
            1 => neon::select_nibble_pairs(block, sel, out),
            _ => neon::select(block, sel, out),
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        let _ = ell;
        select(block, sel, out);
    }
}

/// Level `ell`'s pattern of corner `p` (`ell + kk = 3`): bit
/// `i = (v << ell) | u` is row `y + v·2^H + p·2^{t−ell−1} + u·2^{t−ell}`,
/// i.e. entry bit `v + p·2^{3−ell} + u·2^{4−ell}`.
pub(crate) fn jit_selectors(ell: usize) -> [Selector; 2] {
    debug_assert!(ell <= 3);
    std::array::from_fn(|p| {
        Selector::new((0..8).map(|i| {
            let (v, u) = (i >> ell, i & ((1 << ell) - 1));
            (i, v + (p << (3 - ell)) + (u << (4 - ell)))
        }))
    })
}

/// Entry bit of pattern bit `i` of bit-round corner `(p, b)` at level
/// `ell` after `kk` folds, for a row `y` with `q = y >> H`: row
/// `y + b·2^{y_bits} + v·2^{low_bits} + p·2^{t−ell−1} + u·2^{t−ell}`.
fn bit_round_w(ell: usize, kk: usize, q: usize, p: usize, b: usize, i: usize) -> usize {
    let (v, u) = (i >> ell, i & ((1 << ell) - 1));
    q + (b << (2 - ell - kk)) + (v << (3 - ell - kk)) + (p << (3 - ell)) + (u << (4 - ell))
}

/// The selectors of bit round `j` of level `ell` (`ell + j ≤ 3`).
pub(crate) enum BitSelectors {
    /// `nb = 1`, rows paired (`ell = 0`, `j = 1`): per `q`, the low nibble
    /// from row `y0` and the high one from `y0 + 1`.
    Paired(Vec<[Selector; 2]>),
    /// `nb ≤ 2`: the tuple byte, per `q`.
    Tuple(Vec<Selector>),
    /// `nb = 4` (`q = 0`): the `ll` and `hh` pair bytes ([`select_pairs`]
    /// merges `lh` and `hl` from them).
    Pairs([Selector; 2]),
}

impl BitSelectors {
    pub(crate) fn new(ell: usize, j: usize, paired: bool) -> Self {
        let kk = j - 1;
        let nb = 1usize << (ell + kk);
        let qs = 1usize << (2 - ell - kk);
        let corner_bits = |q: usize, corner: usize, shift: usize| {
            let (p, b) = (corner >> 1, corner & 1);
            (0..nb).map(move |i| (shift + i, bit_round_w(ell, kk, q, p, b, i)))
        };
        if paired {
            debug_assert_eq!(nb, 1);
            Self::Paired(
                (0..qs)
                    .map(|q| {
                        let a =
                            Selector::new((0..4).flat_map(|corner| corner_bits(q, corner, corner)));
                        let b = Selector::new(
                            (0..4).flat_map(|corner| corner_bits(q, corner, 4 + corner)),
                        );
                        [a, b]
                    })
                    .collect(),
            )
        } else if nb <= 2 {
            Self::Tuple(
                (0..qs)
                    .map(|q| {
                        Selector::new((0..4).flat_map(|corner| corner_bits(q, corner, corner * nb)))
                    })
                    .collect(),
            )
        } else {
            // E_lo, E_hi, O_lo, O_hi = corners 0, 1, 2, 3; each pair byte
            // has its O pattern low and its E pattern high.
            let pair = |o: usize, e: usize| {
                Selector::new(corner_bits(0, o, 0).chain(corner_bits(0, e, 4)))
            };
            Self::Pairs([pair(2, 0), pair(3, 1)])
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use std::mem::MaybeUninit;

    use core::arch::aarch64::{
        uint8x16_t, vaddw_high_u32, vaddw_u32, vandq_u8, vbslq_u8, vdupq_n_u8, vget_low_u32,
        vld1q_u8, vld1q_u32, vld1q_u64, vorrq_u8, vqtbl1q_u8, vreinterpretq_u8_u64, vshlq_n_u8,
        vshrq_n_u8, vsliq_n_u8, vsriq_n_u8, vst1q_u8, vst1q_u64, vuzp1q_u8, vuzp2q_u8, vzip1q_u8,
        vzip2q_u8,
    };

    use super::Selector;

    /// [`super::super::transpose_blocks`] on two word sets at once, one per
    /// 64-bit lane: the same delta swaps, each confined to a byte, as byte
    /// shift-and-insert and bit selects.
    #[inline(always)]
    fn transpose_blocks2(w: &mut [uint8x16_t; 8]) {
        // SAFETY: register-only NEON operations.
        unsafe {
            for i in 0..4 {
                let (a, b) = (w[i], w[i + 4]);
                w[i + 4] = vsriq_n_u8(b, a, 4);
                w[i] = vsliq_n_u8(a, b, 4);
            }
            let (m33, mcc) = (vdupq_n_u8(0x33), vdupq_n_u8(0xCC));
            for i in [0, 1, 4, 5] {
                let (a, b) = (w[i], w[i + 2]);
                w[i + 2] = vbslq_u8(m33, vshrq_n_u8(a, 2), b);
                w[i] = vbslq_u8(mcc, vshlq_n_u8(b, 2), a);
            }
            let (m55, maa) = (vdupq_n_u8(0x55), vdupq_n_u8(0xAA));
            for i in [0, 2, 4, 6] {
                let (a, b) = (w[i], w[i + 1]);
                w[i + 1] = vbslq_u8(m55, vshrq_n_u8(a, 1), b);
                w[i] = vbslq_u8(maa, vshlq_n_u8(b, 1), a);
            }
        }
    }

    /// Group `g` of the eight rows `y0..y0 + 8` of [`super::NibbleRows::new`]
    /// (`rows`: those rows, `groups · 64` entries each). Rows `2p` and
    /// `2p + 1` are done together, one per lane: their sixteen words at each
    /// nibble position `w` are one load straight off `col`, one transpose
    /// pass serves both, and a byte zip of the low and high patterns gives the
    /// 16-bit entries, eight per store. With `nontemporal`, the stores are
    /// non-temporal pairs.
    #[inline(always)]
    pub(super) fn rows8(
        col: &[u64],
        y0: usize,
        h: usize,
        rows: &mut [MaybeUninit<u16>],
        groups: usize,
        g: usize,
        nontemporal: bool,
    ) {
        assert!(g < groups && rows.len() == 8 * groups * 64);
        assert!(y0 + 8 <= 1 << h && col.len() >= 16 << h);
        let src = col.as_ptr();
        let dst = rows.as_mut_ptr().cast::<u16>();
        // SAFETY: the loads read words `y0 + w·2^h + j` (`w < 16`, `j < 8`),
        // below `16·2^h ≤ col.len()` by the assertions; the stores write
        // entries `64·(j·groups + g) + i` (`i < 64`) of `rows`, in bounds as
        // `j < 8` and `g < groups`.
        unsafe {
            for p in 0..4 {
                let mut lo: [uint8x16_t; 8] = std::array::from_fn(|w| {
                    vreinterpretq_u8_u64(vld1q_u64(src.add(y0 + (w << h) + 2 * p)))
                });
                let mut hi: [uint8x16_t; 8] = std::array::from_fn(|w| {
                    vreinterpretq_u8_u64(vld1q_u64(src.add(y0 + ((w + 8) << h) + 2 * p)))
                });
                transpose_blocks2(&mut lo);
                transpose_blocks2(&mut hi);
                // Entries `8w..8w + 8` of row `2p` are the zip of the low
                // halves of word `w`'s patterns, those of row `2p + 1` the
                // zip of the high halves.
                let at = [2 * p, 2 * p + 1].map(|j| dst.add((j * groups + g) * 64).cast::<u8>());
                if nontemporal {
                    for w in [0, 2, 4, 6] {
                        store_pair_nontemporal(
                            at[0].add(16 * w),
                            vzip1q_u8(lo[w], hi[w]),
                            vzip1q_u8(lo[w + 1], hi[w + 1]),
                        );
                        store_pair_nontemporal(
                            at[1].add(16 * w),
                            vzip2q_u8(lo[w], hi[w]),
                            vzip2q_u8(lo[w + 1], hi[w + 1]),
                        );
                    }
                } else {
                    for w in 0..8 {
                        vst1q_u8(at[0].add(16 * w), vzip1q_u8(lo[w], hi[w]));
                        vst1q_u8(at[1].add(16 * w), vzip2q_u8(lo[w], hi[w]));
                    }
                }
            }
        }
    }

    /// [`column_sums`] takes fewer than `2^SUM_LOG_ROWS` rows, which keeps
    /// its 64-bit lanes (two limbs below `2^32` per row) from wrapping.
    pub(super) const SUM_LOG_ROWS: usize = 31;

    /// The entry sums of [`super::NibbleRows::column_folds`] (`Σ_y lo_y[e &
    /// 0xFF] + hi_y[e >> 8]` over the rows, wrapping), four rows per sweep
    /// over the entries: each row's two subset-sum tables are built by
    /// doubling (`T[v + 2^u] = T[v] + w_u`), and each entry adds the four
    /// rows' eight table values as 32-bit limbs into four 64-bit lanes, one
    /// accumulator load and store per four rows. The limbs recombine to the
    /// same `u128` sums: a lane gets two limbs below `2^32` per row, so with
    /// fewer than `2^31` rows ([`SUM_LOG_ROWS`]) it does not wrap, and
    /// `Σ_k 2^{32k}·lane_k` is the wrapping sum of the table values.
    pub(super) fn column_sums(
        data: &[u16],
        h: usize,
        lanes: usize,
        exponents: &[u128],
    ) -> Vec<u128> {
        #[cfg(feature = "parallel")]
        use rayon::prelude::*;

        assert!(h < SUM_LOG_ROWS);
        let rows = 1usize << h;
        assert_eq!(data.len(), rows * lanes);
        assert_eq!(exponents.len(), 16 << h);
        let fold_rows = |range: std::ops::Range<usize>, acc: &mut [[u64; 4]]| {
            let mut tables = [[0u128; 512]; 4];
            let mut y = range.start;
            while y < range.end {
                let n = (range.end - y).min(4);
                for (r, table) in tables.iter_mut().enumerate() {
                    if r < n {
                        let (lo, hi) = table.split_at_mut(256);
                        subset_sums(lo, std::array::from_fn(|w| exponents[(y + r) | (w << h)]));
                        subset_sums(
                            hi,
                            std::array::from_fn(|w| exponents[(y + r) | ((w + 8) << h)]),
                        );
                    } else {
                        // Past the range: a row that adds nothing.
                        table.fill(0);
                    }
                }
                let entries: [&[u16]; 4] = std::array::from_fn(|r| {
                    let y = y + r.min(n - 1);
                    &data[y * lanes..(y + 1) * lanes]
                });
                sweep4(&tables, entries, acc);
                y += n;
            }
        };
        #[cfg(feature = "parallel")]
        let acc = {
            // Whole sweeps per task: a multiple of four rows.
            let chunk = rows
                .div_ceil(4 * rayon::current_num_threads().max(1))
                .next_multiple_of(4);
            (0..rows.div_ceil(chunk))
                .into_par_iter()
                .map(|i| {
                    let mut acc = vec![[0u64; 4]; lanes];
                    fold_rows(i * chunk..((i + 1) * chunk).min(rows), &mut acc);
                    acc
                })
                .reduce(
                    || vec![[0u64; 4]; lanes],
                    |mut a, b| {
                        for (x, y) in a.iter_mut().zip(b) {
                            for (x, y) in x.iter_mut().zip(y) {
                                *x += y;
                            }
                        }
                        a
                    },
                )
        };
        #[cfg(not(feature = "parallel"))]
        let acc = {
            let mut acc = vec![[0u64; 4]; lanes];
            fold_rows(0..rows, &mut acc);
            acc
        };
        acc.iter()
            .map(|a| {
                u128::from(a[0])
                    .wrapping_add(u128::from(a[1]) << 32)
                    .wrapping_add(u128::from(a[2]) << 64)
                    .wrapping_add(u128::from(a[3]) << 96)
            })
            .collect()
    }

    /// `table[v] = Σ_{u ∈ v} weights[u]` (wrapping) over the 256 subsets `v`.
    #[inline(always)]
    fn subset_sums(table: &mut [u128], weights: [u128; 8]) {
        assert_eq!(table.len(), 256);
        table[0] = 0;
        for (u, &weight) in weights.iter().enumerate() {
            let (done, rest) = table.split_at_mut(1 << u);
            for (o, &d) in rest[..1 << u].iter_mut().zip(done.iter()) {
                *o = d.wrapping_add(weight);
            }
        }
    }

    /// `acc[i][k] += limb k of tables[r][e & 0xFF] + limb k of
    /// tables[r][256 + (e >> 8)]` over the four rows `r`, `e = entries[r][i]`.
    #[inline(never)]
    fn sweep4(tables: &[[u128; 512]; 4], entries: [&[u16]; 4], acc: &mut [[u64; 4]]) {
        let lanes = acc.len();
        assert!(entries.iter().all(|e| e.len() == lanes));
        // SAFETY: every table index is below 512 (a byte, or 256 plus a
        // byte) and every entry index below `lanes`, the length of `acc` and
        // of each `entries[r]` by the assertion.
        unsafe {
            for i in 0..lanes {
                let a = acc.get_unchecked_mut(i).as_mut_ptr();
                let mut a01 = vld1q_u64(a);
                let mut a23 = vld1q_u64(a.add(2));
                for r in 0..4 {
                    let e = usize::from(*entries[r].get_unchecked(i));
                    let t = tables[r].as_ptr();
                    let lo = vld1q_u32(t.add(e & 0xFF).cast::<u32>());
                    let hi = vld1q_u32(t.add(256 + (e >> 8)).cast::<u32>());
                    a01 = vaddw_u32(a01, vget_low_u32(lo));
                    a23 = vaddw_high_u32(a23, lo);
                    a01 = vaddw_u32(a01, vget_low_u32(hi));
                    a23 = vaddw_high_u32(a23, hi);
                }
                vst1q_u64(a, a01);
                vst1q_u64(a.add(2), a23);
            }
        }
    }

    /// `a` and then `b` to the 32 bytes at `at`, as one non-temporal pair.
    ///
    /// # Safety
    /// The 32 bytes at `at` must be writable.
    #[inline(always)]
    unsafe fn store_pair_nontemporal(at: *mut u8, a: uint8x16_t, b: uint8x16_t) {
        // SAFETY: the caller guarantees the 32 bytes; `stnp` is a plain store
        // pair with a cache hint and touches nothing else.
        unsafe {
            core::arch::asm!(
                "stnp {a:q}, {b:q}, [{at}]",
                a = in(vreg) a,
                b = in(vreg) b,
                at = in(reg) at,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Sixteen entries at a time: the low and high bytes unzipped, split
    /// into nibbles once, then four `TBL`s and three `ORR`s per selector.
    #[inline(always)]
    pub(super) fn select<const K: usize>(
        block: &[u16; 64],
        sel: &[Selector; K],
        out: &mut [[u8; 64]; K],
    ) {
        // SAFETY: `block` is 128 bytes, each `out[i]` 64; every access
        // below is at an offset `< 128` / `< 64` in 16-byte steps.
        unsafe {
            let tables: [[core::arch::aarch64::uint8x16_t; 4]; K] = std::array::from_fn(|i| {
                std::array::from_fn(|n| vld1q_u8(sel[i].tables[n].as_ptr()))
            });
            let mask = vdupq_n_u8(0x0F);
            let src = block.as_ptr().cast::<u8>();
            for c in 0..4 {
                let b0 = vld1q_u8(src.add(32 * c));
                let b1 = vld1q_u8(src.add(32 * c + 16));
                let lo = vuzp1q_u8(b0, b1);
                let hi = vuzp2q_u8(b0, b1);
                let n0 = vandq_u8(lo, mask);
                let n1 = vshrq_n_u8(lo, 4);
                let n2 = vandq_u8(hi, mask);
                let n3 = vshrq_n_u8(hi, 4);
                for i in 0..K {
                    let t = &tables[i];
                    let v = vorrq_u8(
                        vorrq_u8(vqtbl1q_u8(t[0], n0), vqtbl1q_u8(t[1], n1)),
                        vorrq_u8(vqtbl1q_u8(t[2], n2), vqtbl1q_u8(t[3], n3)),
                    );
                    vst1q_u8(out[i].as_mut_ptr().add(16 * c), v);
                }
            }
        }
    }

    /// [`super::select_pairs`]: `ll` and `hh` as [`select`] makes them,
    /// then `lh` and `hl` with one `BSL` each (high nibble from the first
    /// operand, low nibble from the second).
    #[inline(always)]
    pub(super) fn select_pairs(block: &[u16; 64], sel: &[Selector; 2], out: &mut [[u8; 64]; 4]) {
        // SAFETY: `block` is 128 bytes, each `out[i]` 64; every access
        // below is at an offset `< 128` / `< 64` in 16-byte steps.
        unsafe {
            let tables: [[core::arch::aarch64::uint8x16_t; 4]; 2] = std::array::from_fn(|i| {
                std::array::from_fn(|n| vld1q_u8(sel[i].tables[n].as_ptr()))
            });
            let mask = vdupq_n_u8(0x0F);
            let high = vdupq_n_u8(0xF0);
            let src = block.as_ptr().cast::<u8>();
            for c in 0..4 {
                let b0 = vld1q_u8(src.add(32 * c));
                let b1 = vld1q_u8(src.add(32 * c + 16));
                let lo = vuzp1q_u8(b0, b1);
                let hi = vuzp2q_u8(b0, b1);
                let n0 = vandq_u8(lo, mask);
                let n1 = vshrq_n_u8(lo, 4);
                let n2 = vandq_u8(hi, mask);
                let n3 = vshrq_n_u8(hi, 4);
                let [ll, hh] = tables.map(|t| {
                    vorrq_u8(
                        vorrq_u8(vqtbl1q_u8(t[0], n0), vqtbl1q_u8(t[1], n1)),
                        vorrq_u8(vqtbl1q_u8(t[2], n2), vqtbl1q_u8(t[3], n3)),
                    )
                });
                vst1q_u8(out[0].as_mut_ptr().add(16 * c), ll);
                vst1q_u8(out[1].as_mut_ptr().add(16 * c), hh);
                vst1q_u8(out[2].as_mut_ptr().add(16 * c), vbslq_u8(high, ll, hh));
                vst1q_u8(out[3].as_mut_ptr().add(16 * c), vbslq_u8(high, hh, ll));
            }
        }
    }

    /// Level 0's selection: the entries' bytes, unzipped.
    #[inline(always)]
    pub(super) fn split_bytes(block: &[u16; 64], out: &mut [[u8; 64]; 2]) {
        // SAFETY: as `select`.
        unsafe {
            let src = block.as_ptr().cast::<u8>();
            for c in 0..4 {
                let b0 = vld1q_u8(src.add(32 * c));
                let b1 = vld1q_u8(src.add(32 * c + 16));
                vst1q_u8(out[0].as_mut_ptr().add(16 * c), vuzp1q_u8(b0, b1));
                vst1q_u8(out[1].as_mut_ptr().add(16 * c), vuzp2q_u8(b0, b1));
            }
        }
    }

    /// Level 1's selection: the first selector's tables for nibbles 1 and
    /// 3 are zero and so are the second's for 0 and 2, so each pattern is
    /// two `TBL`s and an `ORR`.
    #[inline(always)]
    pub(super) fn select_nibble_pairs(
        block: &[u16; 64],
        sel: &[Selector; 2],
        out: &mut [[u8; 64]; 2],
    ) {
        debug_assert!(
            [
                sel[0].tables[1],
                sel[0].tables[3],
                sel[1].tables[0],
                sel[1].tables[2]
            ]
            .iter()
            .all(|t| t.iter().all(|&x| x == 0))
        );
        // SAFETY: as `select`.
        unsafe {
            let t0 = vld1q_u8(sel[0].tables[0].as_ptr());
            let t2 = vld1q_u8(sel[0].tables[2].as_ptr());
            let t1 = vld1q_u8(sel[1].tables[1].as_ptr());
            let t3 = vld1q_u8(sel[1].tables[3].as_ptr());
            let mask = vdupq_n_u8(0x0F);
            let src = block.as_ptr().cast::<u8>();
            for c in 0..4 {
                let b0 = vld1q_u8(src.add(32 * c));
                let b1 = vld1q_u8(src.add(32 * c + 16));
                let lo = vuzp1q_u8(b0, b1);
                let hi = vuzp2q_u8(b0, b1);
                let p0 = vorrq_u8(
                    vqtbl1q_u8(t0, vandq_u8(lo, mask)),
                    vqtbl1q_u8(t2, vandq_u8(hi, mask)),
                );
                let p1 = vorrq_u8(
                    vqtbl1q_u8(t1, vshrq_n_u8(lo, 4)),
                    vqtbl1q_u8(t3, vshrq_n_u8(hi, 4)),
                );
                vst1q_u8(out[0].as_mut_ptr().add(16 * c), p0);
                vst1q_u8(out[1].as_mut_ptr().add(16 * c), p1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entry `(y, g, m)` holds, as bit `w`, the bit of column `64g +
    /// col_of(m)` at row `y + w·2^H`; on aarch64 the eight-row kernel gives
    /// the same rows with plain and with non-temporal stores, and so does the
    /// generic loop eight rows at a time.
    #[test]
    fn nibble_rows_hold_the_column_bits() {
        // `t = 4, 5, 6` build their rows 1, 2 and 4 at a time, the rest 8.
        for (t, groups) in [(4usize, 1usize), (5, 2), (6, 1), (7, 3), (9, 2)] {
            let h = t - 4;
            let mut state = 0x9E37_79B9_7F4A_7C15 ^ (t * 31 + groups) as u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let packed: Vec<Vec<u64>> = (0..groups)
                .map(|_| (0..1usize << t).map(|_| next()).collect())
                .collect();
            let rows = NibbleRows::new(t, &packed, groups);
            for y in 0..1usize << h {
                for g in 0..groups {
                    let block = rows.block(y, g);
                    for m in 0..64 {
                        let c = crate::bitz::kernels::col_of(m);
                        let want = (0..16).fold(0u16, |e, w| {
                            e | (((packed[g][y + (w << h)] >> c) & 1) as u16) << w
                        });
                        assert_eq!(block[m], want, "t={t} groups={groups} y={y} g={g} m={m}");
                    }
                }
            }
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            if h >= 3 {
                for nontemporal in [false, true] {
                    let mut data = vec![MaybeUninit::<u16>::uninit(); rows.data.len()];
                    for (i, chunk) in data.chunks_mut(8 * groups * 64).enumerate() {
                        for g in 0..groups {
                            neon::rows8(&packed[g], 8 * i, h, chunk, groups, g, nontemporal);
                        }
                    }
                    // SAFETY: the chunks partition `data`, and each was
                    // written in full for every group.
                    let data: Vec<u16> = data.iter().map(|e| unsafe { e.assume_init() }).collect();
                    assert_eq!(data, rows.data, "t={t} groups={groups} nontemporal={nontemporal}");
                }
                let mut data = vec![MaybeUninit::<u16>::uninit(); rows.data.len()];
                for (i, chunk) in data.chunks_mut(8 * groups * 64).enumerate() {
                    for g in 0..groups {
                        rows_generic(&packed[g], 8 * i, h, 8, chunk, groups, g);
                    }
                }
                // SAFETY: as above.
                let data: Vec<u16> = data.iter().map(|e| unsafe { e.assume_init() }).collect();
                assert_eq!(data, rows.data, "t={t} groups={groups} generic");
            }
        }
    }

    /// The NEON column sums equal the portable ones, also where the sums
    /// wrap and where a task has fewer than four rows.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[test]
    fn neon_column_sums_match_the_portable_ones() {
        for (t, groups) in [(4usize, 1usize), (5, 2), (6, 1), (7, 3), (9, 2), (10, 1)] {
            let h = t - 4;
            let mut state = 0xC0DE_5EED ^ (t * 31 + groups) as u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let packed: Vec<Vec<u64>> = (0..groups)
                .map(|_| (0..1usize << t).map(|_| next()).collect())
                .collect();
            // Exponents near 2^127, so the sums wrap.
            let exponents: Vec<u128> = (0..1usize << t)
                .map(|_| (u128::from(next()) << 64 | u128::from(next())) >> 1)
                .collect();
            let rows = NibbleRows::new(t, &packed, groups);
            let lanes = groups * 64;
            assert_eq!(
                neon::column_sums(&rows.data, h, lanes, &exponents),
                rows.column_sums(h, lanes, &exponents),
                "t={t} groups={groups}"
            );
        }
    }

    #[test]
    fn selections_cover_every_sixteen_bit_entry() {
        // Include both byte projections, reversed bits, and a selection
        // crossing nibble/byte boundaries. Every input bit pattern is
        // checked, including all vector packing boundaries in each block.
        let selectors = [
            Selector::new((0..8).map(|k| (k, k))),
            Selector::new((0..8).map(|k| (k, k + 8))),
            Selector::new((0..8).map(|k| (k, 15 - k))),
            Selector::new((0..8).map(|k| (k, (3 * k + 5) % 16))),
        ];
        for start in (0..=u16::MAX as usize).step_by(64) {
            let a = std::array::from_fn(|i| (start + i) as u16);
            let b = a.map(|x| x.reverse_bits() ^ 0xA55A);
            let mut got = [[0u8; 64]; 4];
            select(&a, &selectors, &mut got);
            for (row, selector) in got.iter().zip(&selectors) {
                assert_eq!(*row, a.map(|x| selector.apply(x)), "start {start}");
            }
            let paired = select_pair(&a, &b, &selectors[2], &selectors[3]);
            let want = std::array::from_fn(|i| selectors[2].apply(a[i]) | selectors[3].apply(b[i]));
            assert_eq!(paired, want, "paired start {start}");
        }
    }

    #[test]
    fn interleave_preserves_all_bytes_and_output_boundaries() {
        for start in (0..=u16::MAX as usize).step_by(64) {
            let words: [u16; 64] = std::array::from_fn(|i| (start + i) as u16);
            let lo = words.map(|x| x as u8);
            let hi = words.map(|x| (x >> 8) as u8);
            let mut out = [MaybeUninit::new(0xA55Au16); 66];
            interleave_bytes(&lo, &hi, &mut out[1..65]);
            // SAFETY: all slots were initialized before the call, which
            // must only replace the middle 64 entries.
            let out = out.map(|x| unsafe { x.assume_init() });
            assert_eq!(out[0], 0xA55A);
            assert_eq!(out[65], 0xA55A);
            assert_eq!(&out[1..65], &words);
        }
    }
}
