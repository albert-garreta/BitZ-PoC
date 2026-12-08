//! The dense-round arithmetic of the parity prover: the Gruen round sums,
//! the fused fold-and-round pass, and the just-in-time variants of the
//! first two dense rounds that read their entries through the per-position
//! value tables instead of a materialised layer.
//!
//! NEON kernels on aarch64 (register-resident unreduced accumulators, the
//! pass-fixed fold multiplier preprocessed, two independent chains per
//! loop where the registers allow), four-lane VPCLMUL kernels on x86 with
//! AVX-512, generic field arithmetic elsewhere. All compute the same field
//! elements: only exact operations are reordered — the unreduced carryless
//! products are XOR-combined and reduced once per accumulator, and
//! reduction is `F₂`-linear — so every transcript byte is unchanged.

use std::mem::MaybeUninit;

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::cfg_into_iter;
use field::Gf128 as Gf;
use crate::utils::wide_mul::WideMulAcc;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq"
))]
mod x86;
#[cfg(not(any(
    all(
        target_arch = "x86_64",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    ),
    all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_feature = "aes"
    )
)))]
use generic as backend;
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_feature = "aes"
))]
use neon as backend;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq"
))]
use x86 as backend;

/// Whether the selected backend evaluates compact nibble tables directly.
/// Keep this gate identical to the x86 backend and factored-fold dispatch.
#[cfg(feature = "parallel")]
pub(super) const HAS_NATIVE_FACTORED_LOOKUP: bool = cfg!(all(
    target_arch = "x86_64",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq"
));

pub(crate) mod double;

/// The longest run one task handles when a round has a single row (the
/// flat rounds and the `s = 0` layers).
const MAX_TASK: usize = 1 << 12;

/// Pattern blocks come transposed ([`super::forest::transpose_blocks`]):
/// position `m` of a 64-byte block holds column `((m & 7) << 3) | (m >> 3)`
/// of its group. Weights are handed over in the same order (`eq_t`), zero
/// past the group's last column, so only stores need the column back.
#[inline(always)]
pub(crate) fn col_of(m: usize) -> usize {
    ((m & 7) << 3) | (m >> 3)
}

/// The weight of a dense round: `eq_y[y] · eq_c[c]` over rows `y` of
/// `eq_c.len()` entries (`eq_y = [1]` for a single row).
#[derive(Clone, Copy)]
pub(crate) struct Weights<'a> {
    pub eq_c: &'a [Gf],
    pub eq_y: &'a [Gf],
}

impl Weights<'_> {
    fn width(&self) -> usize {
        self.eq_c.len()
    }

    fn rows(&self) -> usize {
        self.eq_y.len()
    }

    /// The task length: whole rows when there are several, runs of at
    /// most [`MAX_TASK`] entries when there is one.
    fn task_len(&self) -> usize {
        if self.rows() > 1 {
            self.width()
        } else {
            self.width().min(MAX_TASK).max(1)
        }
    }

    /// The row and the column offset of task `i`.
    fn task_pos(&self, i: usize) -> (usize, usize) {
        let start = i * self.task_len();
        let y = start / self.width();
        (y, start - y * self.width())
    }
}

/// Sums the per-task partials — exact in any order (characteristic two).
fn total(partials: Vec<(Gf, Gf)>) -> (Gf, Gf) {
    partials
        .into_iter()
        .fold((Gf::zero(), Gf::zero()), |(a, b), (x, y)| (a + x, b + y))
}

/// `Σ eq·E_end·O_end` and `Σ eq·(E_hi − E_lo)(O_hi − O_lo)` over the four
/// halves, `E_end = E_hi` when `send_one`.
pub(crate) fn round_sums(
    lo_l: &[Gf],
    hi_l: &[Gf],
    lo_r: &[Gf],
    hi_r: &[Gf],
    w: Weights<'_>,
    send_one: bool,
) -> (Gf, Gf) {
    let h = w.width() * w.rows();
    assert_eq!(lo_l.len(), h);
    assert_eq!(hi_l.len(), h);
    assert_eq!(lo_r.len(), h);
    assert_eq!(hi_r.len(), h);
    let task = w.task_len();
    let tasks = h.div_ceil(task);
    // Separate closure types let each scheduler inline its own row arithmetic.
    macro_rules! sum_row {
        () => {
            |i| {
                let (y, c0) = w.task_pos(i);
                let start = i * task;
                let end = (start + task).min(h);
                let ec = &w.eq_c[c0..c0 + (end - start)];
                let (a0, a1, b0, b1) = (
                    &lo_l[start..end],
                    &hi_l[start..end],
                    &lo_r[start..end],
                    &hi_r[start..end],
                );
                let (e, f) = if send_one {
                    round_sums_task::<true>(a0, a1, b0, b1, ec)
                } else {
                    round_sums_task::<false>(a0, a1, b0, b1, ec)
                };
                let wy = w.eq_y[y];
                (e * wy, f * wy)
            }
        };
    }
    #[cfg(feature = "parallel")]
    if let Some(dispatch) = super::row_dispatch::RowDispatch::new(w.rows(), h * 4 * size_of::<Gf>())
    {
        return total(dispatch.map_indices(tasks, |rows| {
            rows.map(sum_row!())
                .fold((Gf::zero(), Gf::zero()), |(a, b), (x, y)| (a + x, b + y))
        }));
    }
    let partials: Vec<(Gf, Gf)> = cfg_into_iter!(0..tasks, 1).map(sum_row!()).collect();
    total(partials)
}

/// [`round_sums`] that also leaves the left half multiplied by the column
/// weights: `lo_l[i]` and `hi_l[i]` become `eq_c[c]·lo_l[i]` and
/// `eq_c[c]·hi_l[i]`, `c` the column of entry `i`, so that the rounds after
/// it take a weighted left half ([`Left::Weighted`]). A slot forms
/// `eq_c[c]·l_end` and `eq_c[c]·(l_hi − l_lo)` anyway, and the other
/// weighted value is their sum, so the stores are the only extra work.
pub(crate) fn round_sums_weigh(
    lo_l: &mut [Gf],
    hi_l: &mut [Gf],
    lo_r: &[Gf],
    hi_r: &[Gf],
    w: Weights<'_>,
    send_one: bool,
) -> (Gf, Gf) {
    let h = w.width() * w.rows();
    assert_eq!(lo_l.len(), h);
    assert_eq!(hi_l.len(), h);
    assert_eq!(lo_r.len(), h);
    assert_eq!(hi_r.len(), h);
    let task = w.task_len();
    let partials: Vec<(Gf, Gf)> = crate::cfg_chunks_mut!(lo_l, task)
        .zip(crate::cfg_chunks_mut!(hi_l, task))
        .zip(crate::cfg_chunks!(lo_r, task))
        .zip(crate::cfg_chunks!(hi_r, task))
        .enumerate()
        .map(|(i, (((a0, a1), b0), b1))| {
            let (y, c0) = w.task_pos(i);
            let ec = &w.eq_c[c0..c0 + a0.len()];
            let (e, f) = if send_one {
                weigh_sums_task::<true>(a0, a1, b0, b1, ec)
            } else {
                weigh_sums_task::<false>(a0, a1, b0, b1, ec)
            };
            let wy = w.eq_y[y];
            (e * wy, f * wy)
        })
        .collect();
    total(partials)
}

/// What the left half of a fused round holds. A slot's weight is its
/// column's `eq_c[c]` (the row's `eq_y[y]` multiplies the task's sums), and
/// that factor commutes with the folds along the rows, so a left half
/// multiplied by it once stays so for every later in-tree round, whose
/// slots then need two carry-less products instead of two multiplies more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Left {
    /// Plain values in and out; each slot multiplies by its weight.
    Plain,
    /// Plain values in, weighted out: the two folded left values are
    /// multiplied by the weight (the slot's own two multiplies, moved) and
    /// stored so.
    Weigh,
    /// Weighted values in and out.
    Weighted,
}

/// [`Left`] as the kernels' const parameter.
pub(crate) const PLAIN: u8 = 0;
pub(crate) const WEIGH: u8 = 1;
pub(crate) const WEIGHTED: u8 = 2;

/// The deferred fold of the previous round fused with this round's sums:
/// the four quarters `q0..q3` of each half (the previous round's top index
/// bit selects `q0 q1` against `q2 q3`, this round's the odd quarters) are
/// folded with `rho` — `q0 + rho·(q2 − q0)` into `q0`, `q1 + rho·(q3 − q1)`
/// into `q1` — and the round sums are accumulated over the folded pairs
/// `(q0, q1)` in the same pass; `left` says whether the left half carries
/// the column weights.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fused_fold_round(
    q0_l: &mut [Gf],
    q1_l: &mut [Gf],
    q2_l: &[Gf],
    q3_l: &[Gf],
    q0_r: &mut [Gf],
    q1_r: &mut [Gf],
    q2_r: &[Gf],
    q3_r: &[Gf],
    rho: Gf,
    w: Weights<'_>,
    send_one: bool,
    left: Left,
) -> (Gf, Gf) {
    let h = w.width() * w.rows();
    for q in [&*q0_l, &*q1_l, q2_l, q3_l, &*q0_r, &*q1_r, q2_r, q3_r] {
        assert_eq!(q.len(), h);
    }
    let task = w.task_len();
    // Expand into each iterator so the fallback retains its direct row closure.
    macro_rules! fold_row {
        () => {
            |(i, (((((((a0, a1), a2), a3), b0), b1), b2), b3))| {
                let (y, c0) = w.task_pos(i);
                let ec = &w.eq_c[c0..c0 + a0.len()];
                let (e, f) = match (left, send_one) {
                    (Left::Plain, false) => {
                        fused_task::<PLAIN, false>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                    (Left::Plain, true) => {
                        fused_task::<PLAIN, true>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                    (Left::Weigh, false) => {
                        fused_task::<WEIGH, false>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                    (Left::Weigh, true) => {
                        fused_task::<WEIGH, true>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                    (Left::Weighted, false) => {
                        fused_task::<WEIGHTED, false>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                    (Left::Weighted, true) => {
                        fused_task::<WEIGHTED, true>(a0, a1, a2, a3, b0, b1, b2, b3, &rho, ec)
                    }
                };
                let wy = w.eq_y[y];
                (e * wy, f * wy)
            }
        };
    }
    #[cfg(feature = "parallel")]
    if let Some(dispatch) = super::row_dispatch::RowDispatch::new(w.rows(), h * 8 * size_of::<Gf>())
    {
        let jobs = q0_l
            .chunks_mut(task)
            .zip(q1_l.chunks_mut(task))
            .zip(q2_l.chunks(task))
            .zip(q3_l.chunks(task))
            .zip(q0_r.chunks_mut(task))
            .zip(q1_r.chunks_mut(task))
            .zip(q2_r.chunks(task))
            .zip(q3_r.chunks(task));
        return total(dispatch.map_jobs(jobs, |rows| {
            rows.into_iter()
                .map(fold_row!())
                .fold((Gf::zero(), Gf::zero()), |(a, b), (x, y)| (a + x, b + y))
        }));
    }
    let jobs = crate::cfg_chunks_mut!(q0_l, task)
        .zip(crate::cfg_chunks_mut!(q1_l, task))
        .zip(crate::cfg_chunks!(q2_l, task))
        .zip(crate::cfg_chunks!(q3_l, task))
        .zip(crate::cfg_chunks_mut!(q0_r, task))
        .zip(crate::cfg_chunks_mut!(q1_r, task))
        .zip(crate::cfg_chunks!(q2_r, task))
        .zip(crate::cfg_chunks!(q3_r, task))
        .enumerate();
    #[cfg(feature = "parallel")]
    let jobs = jobs.with_min_len(super::row_dispatch::fallback_grain(
        w.rows(),
        h * 8 * size_of::<Gf>(),
    ));
    let partials: Vec<(Gf, Gf)> = jobs.map(fold_row!()).collect();
    total(partials)
}

use backend::{fused_task, round_sums_task, weigh_sums_task};

/// The running Gruen sums of one row task — unreduced accumulators.
pub(crate) use backend::Sums;

/// One group of the first just-in-time dense round, slot by slot: `tab[i]`
/// and `pat[i]` (transposed) give the values of corner `i ∈ (E_lo, E_hi,
/// O_lo, O_hi)` at each position (`tab[i][pat[i][m]]`); accumulates the
/// Gruen sums with the transposed weights `eq_t` (64 entries). The prover
/// runs the bucketed form ([`jit_bucket_group`]); this is its reference.
#[cfg(test)]
pub(crate) use backend::jit_sums_group;

/// A column weight in the form the table rounds multiply by. A level's
/// weights are the same for every row, so they are prepared once
/// (preprocessed for the fixed-scalar multiply on aarch64, the plain element
/// elsewhere) and the kernels take a group's 64 in transposed order, zero
/// past the group's last column.
pub(crate) use backend::ColWeight;

/// The per-task scratch of the bucketed first table round: three
/// 256-entry accumulator tables, keyed by an E pattern —
/// `end` (the endpoint corner's), `inf_lo` and `inf_hi` (E_lo's and
/// E_hi's, both fed `eq·ΔO`). Backends may reduce before or after the XOR
/// accumulation; reduction is F₂-linear.
pub(crate) use backend::SumBuckets;

/// One group of the first just-in-time dense round, bucketed: with
/// `pat[i]` the transposed patterns of the corners `(E_lo, E_hi, O_lo,
/// O_hi)` and `tab_o` the two O tables, folds each column's `eq·O_end`
/// into `end[pat_E_end]` and `eq·(O_hi − O_lo)` into `inf_lo[pat_E_lo]`
/// and `inf_hi[pat_E_hi]` — one product per endpoint and difference,
/// sharing the latter between both buckets (unreduced carryless products
/// on aarch64). [`jit_bucket_finish`] contracts the buckets with the E
/// tables.
pub(crate) use backend::jit_bucket_group;

/// `Σ_a T_E_end[a]·end[a]` and `Σ_a T_E_lo[a]·inf_lo[a] + Σ_a T_E_hi[a]·inf_hi[a]`,
/// in the field — the row's `(Σ end, Σ inf)`.
pub(crate) use backend::jit_bucket_finish;

/// [`jit_bucket_finish`] for nibble-additive E tables (`T[x | y << 4] =
/// T[x] + T[y << 4] + T[0]`): `Σ_a T[a]·B[a] = Σ_x T[x]·Σ_y B[x | y << 4] +
/// Σ_{y ≥ 1} (T[y << 4] + T[0])·Σ_x B[x | y << 4]`, so each bucket array
/// costs 31 products of its marginals instead of 256 — the same sums.
pub(crate) use backend::jit_bucket_finish_nibbles;

/// One group of the second just-in-time dense round: corner
/// `i = p·4 + b1·2 + b2` (`p` the half, `b1` the bit folded with `rho`,
/// `b2` this round's bit); writes the folded values
/// `E'(b2) = E(b1=0, b2) + rho·(E(1, b2) − E(0, b2))` to `out_l[b2]` (and
/// `O'` to `out_r`, both `out_l[b].len()` columns wide) and accumulates
/// the round sums over the folded pairs. With `PRE_SCALED`, the tables
/// already include the `1 + rho` and `rho` weights, so a fold is an addition.
/// With `WEIGH`, `out_l` gets `eq_t[m]·E'` instead (the slot's two
/// multiplies, moved; see [`Left::Weigh`]).
pub(crate) use backend::jit_fold_group;

/// The same fold with additive nibble tables (32 stored entries for 256
/// logical values). Native x86 reads those directly. Other backends expand
/// group-local scratch and retain their existing arithmetic kernel.
#[allow(clippy::too_many_arguments)]
pub(crate) fn jit_fold_factored_group<const PRE_SCALED: bool, const WEIGH_LEFT: bool>(
    tab: [&[Gf]; 8],
    pat: &[[u8; 64]; 8],
    rho: &Gf,
    eq_t: &[ColWeight],
    send_one: bool,
    out_l: [&mut [MaybeUninit<Gf>]; 2],
    out_r: [&mut [MaybeUninit<Gf>]; 2],
    sums: &mut Sums,
) {
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    ))]
    x86::jit_fold_factored_group::<PRE_SCALED, WEIGH_LEFT>(
        tab, pat, rho, eq_t, send_one, out_l, out_r, sums,
    );
    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    )))]
    {
        assert!(tab.iter().all(|table| table.len() >= 32));
        let expanded: [[Gf; 256]; 8] = std::array::from_fn(|corner| {
            std::array::from_fn(|pattern| {
                tab[corner][pattern & 15] + tab[corner][16 + (pattern >> 4)]
            })
        });
        backend::jit_fold_group::<PRE_SCALED, WEIGH_LEFT>(
            std::array::from_fn(|corner| expanded[corner].as_slice()),
            pat,
            rho,
            eq_t,
            send_one,
            out_l,
            out_r,
            sums,
        );
    }
}

/// Multiply every value by the same scalar.
pub(crate) use backend::scale_in_place;

/// [`scale_in_place`] over consecutive 256-entry tables that are each
/// nibble-additive (`T[x | y << 4] = T[x] + T[y << 4] + T[0]`, as an outer
/// sum is): 31 multiplications per table instead of 256.
pub(crate) use backend::scale_nibble_tables;

/// `out[x | y << 4] = lo[x] + hi[y]`: the 256-entry outer sum of two
/// 16-entry tables, every slot written once, in index order.
pub(crate) use backend::outer_sum_256;

/// `lo[i] + rho·(hi[i] − lo[i])` into `lo[i]`: a table folded onto its
/// first half.
pub(crate) use backend::fold_into;

/// `values[i] · weights[n − 1 − i]` into `values[i]` over the `n` entries
/// of both.
pub(crate) use backend::multiply_reversed;

/// One group of a product level: `out[c] = tab[0][pat[0][m]] · tab[1][pat[1][m]]`
/// over the `out.len()` columns.
pub(crate) use backend::jit_product_group;

/// `out[i] = a[i] · b[i]` over `out.len()` entries — one row of a product
/// level from the two rows below it.
pub(crate) use backend::product_into;

/// [`scatter_add`] into four buckets at once (`buckets[j][idx[j][m]] +=
/// eq_t[m]`): each weight loaded once for its four additions — the pair
/// buckets of the bit rounds' last pass.
pub(crate) use backend::scatter_add4;

/// `bucket[idx[m]] += eq_t[m]` over a transposed block — the bit rounds'
/// one addition per term. `bucket` must hold 256 entries so every byte
/// index is in bounds; `eq_t` has 64 entries.
pub(crate) use backend::scatter_add;

/// `Σ_k a[k] · b[k]`, accumulated unreduced and reduced once.
pub(crate) use backend::dot;

/// `Σ_a t_e[a] · Σ_b t_o[b] · bucket[a·n + b]` over `n = t_e.len()`
/// entries, the inner sums accumulated unreduced and reduced once each.
pub(crate) use backend::contract;

/// The portable kernels: the field's own operators and the delayed-
/// reduction accumulator. Also the reference the NEON kernels are tested
/// against.
#[allow(dead_code)]
pub(crate) mod generic {
    use std::mem::MaybeUninit;

    use super::Gf;
    use super::WideMulAcc;

    type Wide = <Gf as WideMulAcc>::Wide;

    pub(crate) struct Sums {
        end: Wide,
        inf: Wide,
    }

    impl Sums {
        pub(crate) fn zero() -> Self {
            let zero = Gf::zero();
            Self {
                end: <Gf as WideMulAcc>::wide_zero(&zero),
                inf: <Gf as WideMulAcc>::wide_zero(&zero),
            }
        }

        /// `(Σ end, Σ inf)`, reduced.
        pub(crate) fn finish(self) -> (Gf, Gf) {
            (
                <Gf as WideMulAcc>::from_wide(self.end),
                <Gf as WideMulAcc>::from_wide(self.inf),
            )
        }

        /// `end += (w·l_end)·r_end`, `inf += (w·(l1 − l0))·(r1 − r0)`.
        #[inline(always)]
        fn slot(&mut self, w: Gf, l0: Gf, l1: Gf, r0: Gf, r1: Gf, send_one: bool) {
            let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
            let el = w * le;
            <Gf as WideMulAcc>::wide_add_assign(&mut self.end, &<Gf as WideMulAcc>::mul_wide(&el, &re));
            let ed = w * (l1 - l0);
            <Gf as WideMulAcc>::wide_add_assign(
                &mut self.inf,
                &<Gf as WideMulAcc>::mul_wide(&ed, &(r1 - r0)),
            );
        }

        /// [`Sums::slot`] with the weight already in the left pair:
        /// `end += l_end·r_end`, `inf += (l1 − l0)·(r1 − r0)`.
        #[inline(always)]
        fn slot_weighted(&mut self, l0: Gf, l1: Gf, r0: Gf, r1: Gf, send_one: bool) {
            let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
            <Gf as WideMulAcc>::wide_add_assign(&mut self.end, &<Gf as WideMulAcc>::mul_wide(&le, &re));
            <Gf as WideMulAcc>::wide_add_assign(
                &mut self.inf,
                &<Gf as WideMulAcc>::mul_wide(&(l1 - l0), &(r1 - r0)),
            );
        }
    }

    #[inline(always)]
    pub(super) fn fold(rho: Gf, v0: Gf, v1: Gf) -> Gf {
        v0 + rho * (v1 - v0)
    }

    pub(crate) fn round_sums_task<const SEND_ONE: bool>(
        lo_l: &[Gf],
        hi_l: &[Gf],
        lo_r: &[Gf],
        hi_r: &[Gf],
        w: &[Gf],
    ) -> (Gf, Gf) {
        let mut sums = Sums::zero();
        for c in 0..w.len() {
            sums.slot(w[c], lo_l[c], hi_l[c], lo_r[c], hi_r[c], SEND_ONE);
        }
        sums.finish()
    }

    pub(crate) fn weigh_sums_task<const SEND_ONE: bool>(
        lo_l: &mut [Gf],
        hi_l: &mut [Gf],
        lo_r: &[Gf],
        hi_r: &[Gf],
        w: &[Gf],
    ) -> (Gf, Gf) {
        let mut sums = Sums::zero();
        for c in 0..w.len() {
            let (l0, l1) = (w[c] * lo_l[c], w[c] * hi_l[c]);
            lo_l[c] = l0;
            hi_l[c] = l1;
            sums.slot_weighted(l0, l1, lo_r[c], hi_r[c], SEND_ONE);
        }
        sums.finish()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fused_task<const LEFT: u8, const SEND_ONE: bool>(
        q0_l: &mut [Gf],
        q1_l: &mut [Gf],
        q2_l: &[Gf],
        q3_l: &[Gf],
        q0_r: &mut [Gf],
        q1_r: &mut [Gf],
        q2_r: &[Gf],
        q3_r: &[Gf],
        rho: &Gf,
        w: &[Gf],
    ) -> (Gf, Gf) {
        let send_one = SEND_ONE;
        let mut sums = Sums::zero();
        for c in 0..w.len() {
            let mut fl0 = fold(*rho, q0_l[c], q2_l[c]);
            let mut fl1 = fold(*rho, q1_l[c], q3_l[c]);
            let fr0 = fold(*rho, q0_r[c], q2_r[c]);
            let fr1 = fold(*rho, q1_r[c], q3_r[c]);
            if LEFT == super::WEIGH {
                fl0 = w[c] * fl0;
                fl1 = w[c] * fl1;
            }
            q0_l[c] = fl0;
            q1_l[c] = fl1;
            q0_r[c] = fr0;
            q1_r[c] = fr1;
            if LEFT == super::PLAIN {
                sums.slot(w[c], fl0, fl1, fr0, fr1, send_one);
            } else {
                sums.slot_weighted(fl0, fl1, fr0, fr1, send_one);
            }
        }
        sums.finish()
    }

    #[cfg(test)]
    pub(crate) fn jit_sums_group(
        tab: [&[Gf]; 4],
        pat: &[[u8; 64]; 4],
        eq_t: &[Gf],
        send_one: bool,
        sums: &mut Sums,
    ) {
        assert_eq!(eq_t.len(), 64);
        for m in 0..64 {
            let l0 = tab[0][pat[0][m] as usize];
            let l1 = tab[1][pat[1][m] as usize];
            let r0 = tab[2][pat[2][m] as usize];
            let r1 = tab[3][pat[3][m] as usize];
            sums.slot(eq_t[m], l0, l1, r0, r1, send_one);
        }
    }

    /// The weight itself.
    #[derive(Clone, Copy)]
    pub(crate) struct ColWeight(Gf);

    impl ColWeight {
        pub(crate) fn new(w: &Gf) -> Self {
            Self(*w)
        }
    }

    pub(crate) struct SumBuckets {
        end: Vec<Wide>,
        inf_lo: Vec<Wide>,
        inf_hi: Vec<Wide>,
    }

    impl SumBuckets {
        pub(crate) fn new() -> Self {
            let zero = Gf::zero();
            let fresh = || vec![<Gf as WideMulAcc>::wide_zero(&zero); 256];
            Self {
                end: fresh(),
                inf_lo: fresh(),
                inf_hi: fresh(),
            }
        }

        pub(crate) fn clear(&mut self) {
            let zero = <Gf as WideMulAcc>::wide_zero(&Gf::zero());
            for b in [&mut self.end, &mut self.inf_lo, &mut self.inf_hi] {
                b.fill(zero.clone());
            }
        }
    }

    pub(crate) fn jit_bucket_group(
        tab_o: [&[Gf]; 2],
        pat: &[[u8; 64]; 4],
        eq_t: &[ColWeight],
        send_one: bool,
        bk: &mut SumBuckets,
    ) {
        assert_eq!(eq_t.len(), 64);
        for m in 0..64 {
            let (a_lo, a_hi) = (pat[0][m] as usize, pat[1][m] as usize);
            let o_lo = tab_o[0][pat[2][m] as usize];
            let o_hi = tab_o[1][pat[3][m] as usize];
            let w = eq_t[m].0;
            let (a_end, o_end) = if send_one { (a_hi, o_hi) } else { (a_lo, o_lo) };
            <Gf as WideMulAcc>::wide_add_assign(&mut bk.end[a_end], &<Gf as WideMulAcc>::mul_wide(&w, &o_end));
            let d = <Gf as WideMulAcc>::mul_wide(&w, &(o_hi - o_lo));
            <Gf as WideMulAcc>::wide_add_assign(&mut bk.inf_lo[a_lo], &d);
            <Gf as WideMulAcc>::wide_add_assign(&mut bk.inf_hi[a_hi], &d);
        }
    }

    pub(crate) fn jit_bucket_finish(tab_e: [&[Gf]; 2], send_one: bool, bk: &SumBuckets) -> (Gf, Gf) {
        let zero = Gf::zero();
        let contract = |t: &[Gf], b: &[Wide]| -> Wide {
            let mut acc = <Gf as WideMulAcc>::wide_zero(&zero);
            for a in 0..256 {
                let v = <Gf as WideMulAcc>::from_wide(b[a].clone());
                <Gf as WideMulAcc>::wide_add_assign(&mut acc, &<Gf as WideMulAcc>::mul_wide(&t[a], &v));
            }
            acc
        };
        let t_end = if send_one { tab_e[1] } else { tab_e[0] };
        let end = contract(t_end, &bk.end);
        let mut inf = contract(tab_e[0], &bk.inf_lo);
        <Gf as WideMulAcc>::wide_add_assign(&mut inf, &contract(tab_e[1], &bk.inf_hi));
        (<Gf as WideMulAcc>::from_wide(end), <Gf as WideMulAcc>::from_wide(inf))
    }

    pub(crate) fn jit_bucket_finish_nibbles(
        tab_e: [&[Gf]; 2],
        send_one: bool,
        bk: &SumBuckets,
    ) -> (Gf, Gf) {
        let zero = Gf::zero();
        let contract = |t: &[Gf], b: &[Wide]| -> Wide {
            let mut acc = <Gf as WideMulAcc>::wide_zero(&zero);
            // The reduced sum of the sixteen buckets `b[index(i)]`.
            let marginal = |index: [usize; 16]| -> Gf {
                let mut sum = <Gf as WideMulAcc>::wide_zero(&zero);
                for a in index {
                    <Gf as WideMulAcc>::wide_add_assign(&mut sum, &b[a]);
                }
                <Gf as WideMulAcc>::from_wide(sum)
            };
            for x in 0..16 {
                let lo = marginal(std::array::from_fn(|y| x | (y << 4)));
                <Gf as WideMulAcc>::wide_add_assign(&mut acc, &<Gf as WideMulAcc>::mul_wide(&t[x], &lo));
            }
            for y in 1..16 {
                let hi = marginal(std::array::from_fn(|x| x | (y << 4)));
                let weight = t[y << 4] + t[0];
                <Gf as WideMulAcc>::wide_add_assign(&mut acc, &<Gf as WideMulAcc>::mul_wide(&weight, &hi));
            }
            acc
        };
        let t_end = if send_one { tab_e[1] } else { tab_e[0] };
        let end = contract(t_end, &bk.end);
        let mut inf = contract(tab_e[0], &bk.inf_lo);
        <Gf as WideMulAcc>::wide_add_assign(&mut inf, &contract(tab_e[1], &bk.inf_hi));
        (<Gf as WideMulAcc>::from_wide(end), <Gf as WideMulAcc>::from_wide(inf))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_fold_group<const PRE_SCALED: bool, const WEIGH_LEFT: bool>(
        tab: [&[Gf]; 8],
        pat: &[[u8; 64]; 8],
        rho: &Gf,
        eq_t: &[ColWeight],
        send_one: bool,
        out_l: [&mut [MaybeUninit<Gf>]; 2],
        out_r: [&mut [MaybeUninit<Gf>]; 2],
        sums: &mut Sums,
    ) {
        assert_eq!(eq_t.len(), 64);
        let [out_l0, out_l1] = out_l;
        let [out_r0, out_r1] = out_r;
        let width = out_l0.len();
        let combine = |v0, v1| if PRE_SCALED { v0 + v1 } else { fold(*rho, v0, v1) };
        for m in 0..64 {
            let c = super::col_of(m);
            if c >= width {
                continue;
            }
            let v = |i: usize| tab[i][pat[i][m] as usize];
            let mut fl0 = combine(v(0b000), v(0b010));
            let mut fl1 = combine(v(0b001), v(0b011));
            let fr0 = combine(v(0b100), v(0b110));
            let fr1 = combine(v(0b101), v(0b111));
            let w = eq_t[m].0;
            if WEIGH_LEFT {
                fl0 = w * fl0;
                fl1 = w * fl1;
            }
            out_l0[c].write(fl0);
            out_l1[c].write(fl1);
            out_r0[c].write(fr0);
            out_r1[c].write(fr1);
            if WEIGH_LEFT {
                sums.slot_weighted(fl0, fl1, fr0, fr1, send_one);
            } else {
                sums.slot(w, fl0, fl1, fr0, fr1, send_one);
            }
        }
    }

    pub(crate) fn scale_in_place(values: &mut [Gf], scalar: &Gf) {
        for value in values {
            *value = *value * *scalar;
        }
    }

    /// `w·T[x | y << 4] = w·T[x] + w·(T[y << 4] + T[0])`: the sixteen
    /// products of the low row and fifteen of the high column, then their
    /// outer sum.
    pub(crate) fn scale_nibble_tables(values: &mut [Gf], scalar: &Gf) {
        assert_eq!(values.len() % 256, 0);
        for table in values.chunks_exact_mut(256) {
            let lo: [Gf; 16] = std::array::from_fn(|x| table[x] * *scalar);
            let hi: [Gf; 16] = std::array::from_fn(|y| {
                if y == 0 { Gf::zero() } else { (table[y << 4] + table[0]) * *scalar }
            });
            for (row, &h) in table.chunks_exact_mut(16).zip(&hi) {
                for (slot, &l) in row.iter_mut().zip(&lo) {
                    *slot = l + h;
                }
            }
        }
    }

    pub(crate) fn outer_sum_256(lo: &[Gf; 16], hi: &[Gf; 16], out: &mut [MaybeUninit<Gf>]) {
        assert_eq!(out.len(), 256);
        for (row, &h) in out.chunks_exact_mut(16).zip(hi) {
            for (slot, &l) in row.iter_mut().zip(lo) {
                slot.write(l + h);
            }
        }
    }

    pub(crate) fn fold_into(lo: &mut [Gf], hi: &[Gf], rho: &Gf) {
        assert_eq!(lo.len(), hi.len());
        for (a, &b) in lo.iter_mut().zip(hi) {
            *a = fold(*rho, *a, b);
        }
    }

    pub(crate) fn multiply_reversed(values: &mut [Gf], weights: &[Gf]) {
        assert_eq!(values.len(), weights.len());
        for (value, &weight) in values.iter_mut().zip(weights.iter().rev()) {
            *value = *value * weight;
        }
    }

    pub(crate) fn jit_product_group(tab: [&[Gf]; 2], pat: &[[u8; 64]; 2], out: &mut [MaybeUninit<Gf>]) {
        let width = out.len();
        for m in 0..64 {
            let c = super::col_of(m);
            if c < width {
                out[c].write(tab[0][pat[0][m] as usize] * tab[1][pat[1][m] as usize]);
            }
        }
    }

    pub(crate) fn product_into(a: &[Gf], b: &[Gf], out: &mut [MaybeUninit<Gf>]) {
        let n = out.len();
        assert!(a.len() >= n && b.len() >= n);
        for i in 0..n {
            out[i].write(a[i] * b[i]);
        }
    }

    pub(crate) fn scatter_add(bucket: &mut [Gf], idx: &[u8; 64], eq_t: &[Gf]) {
        assert!(bucket.len() >= 256);
        assert_eq!(eq_t.len(), 64);
        for (&i, &e) in idx.iter().zip(eq_t) {
            bucket[i as usize] += e;
        }
    }

    pub(crate) fn scatter_add4(buckets: [&mut [Gf]; 4], idx: &[[u8; 64]; 4], eq_t: &[Gf]) {
        for (bucket, idx) in buckets.into_iter().zip(idx) {
            scatter_add(bucket, idx, eq_t);
        }
    }

    pub(crate) fn dot(a: &[Gf], b: &[Gf]) -> Gf {
        assert_eq!(a.len(), b.len());
        let mut acc = <Gf as WideMulAcc>::wide_zero(&Gf::zero());
        for (x, y) in a.iter().zip(b) {
            <Gf as WideMulAcc>::wide_add_assign(&mut acc, &<Gf as WideMulAcc>::mul_wide(x, y));
        }
        <Gf as WideMulAcc>::from_wide(acc)
    }

    pub(crate) fn contract(t_e: &[Gf], t_o: &[Gf], bucket: &[Gf]) -> Gf {
        let n = t_e.len();
        assert_eq!(t_o.len(), n);
        assert!(bucket.len() >= n * n);
        let zero = Gf::zero();
        let mut acc = <Gf as WideMulAcc>::wide_zero(&zero);
        for a in 0..n {
            let mut inner = <Gf as WideMulAcc>::wide_zero(&zero);
            for b in 0..n {
                <Gf as WideMulAcc>::wide_add_assign(
                    &mut inner,
                    &<Gf as WideMulAcc>::mul_wide(&t_o[b], &bucket[a * n + b]),
                );
            }
            let inner = <Gf as WideMulAcc>::from_wide(inner);
            <Gf as WideMulAcc>::wide_add_assign(&mut acc, &<Gf as WideMulAcc>::mul_wide(&t_e[a], &inner));
        }
        <Gf as WideMulAcc>::from_wide(acc)
    }
}

/// The aarch64 kernels. Every loop keeps its accumulators in vector
/// registers, folds with the pass-fixed multiplier preprocessed (5 PMULLs
/// per product instead of 7) and, where the body allows, alternates two
/// independent accumulator sets so the PMULL pipes stay fed.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_feature = "aes"
))]
pub(crate) mod neon {
    use core::arch::aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64, vextq_u64, vld1q_u64, vst1q_u64};
    use core::arch::asm;
    use std::mem::MaybeUninit;

    use super::Gf;
    use field::gf128::neon::{
        clmul_256, fold_x64, ld, mul_fixed_wide, pmull_hi, pmull_lo, prep_fixed, reduce_256,
    };

    /// An unreduced 256-bit accumulator.
    pub(super) type Acc = (uint64x2_t, uint64x2_t);

    #[inline(always)]
    pub(super) unsafe fn acc_zero() -> Acc {
        // SAFETY: a plain NEON constant.
        unsafe {
            let z = vdupq_n_u64(0);
            (z, z)
        }
    }

    #[inline(always)]
    pub(super) unsafe fn acc_add(a: &mut Acc, p: (uint64x2_t, uint64x2_t)) {
        // SAFETY: plain NEON XORs.
        unsafe {
            a.0 = veorq_u64(a.0, p.0);
            a.1 = veorq_u64(a.1, p.1);
        }
    }

    #[inline(always)]
    pub(super) unsafe fn to_elt(a: Acc) -> Gf {
        // SAFETY: as `neon::pmull_lo`; `out` is a valid 16-byte word pair.
        unsafe {
            let r = reduce_256(a.0, a.1);
            let mut out = [0u64; 2];
            vst1q_u64(out.as_mut_ptr(), r);
            Gf::from_polynomial_words(out)
        }
    }

    #[inline(always)]
    pub(super) unsafe fn st(x: &mut Gf, v: uint64x2_t) {
        // SAFETY: `out` is a valid 16-byte word pair.
        unsafe {
            let mut out = [0u64; 2];
            vst1q_u64(out.as_mut_ptr(), v);
            *x = Gf::from_polynomial_words(out);
        }
    }

    #[inline(always)]
    unsafe fn st_uninit(x: &mut MaybeUninit<Gf>, v: uint64x2_t) {
        // SAFETY: `out` is a valid 16-byte word pair.
        unsafe {
            let mut out = [0u64; 2];
            vst1q_u64(out.as_mut_ptr(), v);
            x.write(Gf::from_polynomial_words(out));
        }
    }

    /// Reduced multiply on register-resident vectors: 4-PMULL schoolbook
    /// to the raw 3-limb product, two `fold_x64` stages (6 PMULLs).
    #[inline(always)]
    pub(super) unsafe fn mul_red(
        a: uint64x2_t,
        b: uint64x2_t,
        g: uint64x2_t,
        z: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let t00 = pmull_lo(a, b);
            let t11 = pmull_hi(a, b);
            let bsw = vextq_u64(b, b, 1);
            let mid = veorq_u64(pmull_lo(a, bsw), pmull_hi(a, bsw));
            let t1 = fold_x64(mid, t11, g, z);
            fold_x64(t00, t1, g, z)
        }
    }

    /// Reduced multiply by the preprocessed pass-fixed scalar `(rl, rh)`.
    #[inline(always)]
    unsafe fn mul_fixed(
        av: uint64x2_t,
        rl: uint64x2_t,
        rh: uint64x2_t,
        g: uint64x2_t,
        z: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let (tl, tm) = mul_fixed_wide(av, rl, rh);
            fold_x64(tl, tm, g, z)
        }
    }

    /// `v0 + rho·(v1 − v0)` with `rho` preprocessed.
    #[inline(always)]
    pub(super) unsafe fn fold1(
        rl: uint64x2_t,
        rh: uint64x2_t,
        g: uint64x2_t,
        z: uint64x2_t,
        v0: uint64x2_t,
        v1: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`.
        unsafe { veorq_u64(v0, mul_fixed(veorq_u64(v1, v0), rl, rh, g, z)) }
    }

    /// The Gruen slot: `end += (w·l_end)⊗r_end`, `inf += (w·(l1⊕l0))⊗(r1⊕r0)`
    /// with the outer products left unreduced.
    #[cfg(test)]
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn slot(
        w: uint64x2_t,
        l0: uint64x2_t,
        l1: uint64x2_t,
        r0: uint64x2_t,
        r1: uint64x2_t,
        send_one: bool,
        g: uint64x2_t,
        z: uint64x2_t,
        end: &mut Acc,
        inf: &mut Acc,
    ) {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
            let el = mul_red(w, le, g, z);
            acc_add(end, clmul_256(el, re));
            let ed = mul_red(w, veorq_u64(l1, l0), g, z);
            acc_add(inf, clmul_256(ed, veorq_u64(r1, r0)));
        }
    }

    /// `slot` with the weight already in the left pair:
    /// `end += l_end⊗r_end`, `inf += (l1⊕l0)⊗(r1⊕r0)`, unreduced — the
    /// same products, since `w·l` was reduced where it was formed.
    #[inline(always)]
    unsafe fn slot_weighted(
        l0: uint64x2_t,
        l1: uint64x2_t,
        r0: uint64x2_t,
        r1: uint64x2_t,
        send_one: bool,
        end: &mut Acc,
        inf: &mut Acc,
    ) {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
            acc_add(end, clmul_256(le, re));
            acc_add(inf, clmul_256(veorq_u64(l1, l0), veorq_u64(r1, r0)));
        }
    }

    pub(crate) struct Sums {
        end: Acc,
        inf: Acc,
    }

    impl Sums {
        pub(crate) fn zero() -> Self {
            // SAFETY: plain NEON constants.
            unsafe {
                Self {
                    end: acc_zero(),
                    inf: acc_zero(),
                }
            }
        }

        /// `(Σ end, Σ inf)`, reduced.
        pub(crate) fn finish(self) -> (Gf, Gf) {
            // SAFETY: as `neon::pmull_lo`.
            unsafe { (to_elt(self.end), to_elt(self.inf)) }
        }
    }

    /// An unreduced sum of products kept in three limbs, `lo + X^64·mid +
    /// X^128·hi`: a product goes in as its four partial products, without
    /// the two shifts that place its middle limb, which [`to_elt3`] applies
    /// once to the sum. The same field element as summing the 256-bit
    /// products, since the placement is `F₂`-linear.
    type Acc3 = (uint64x2_t, uint64x2_t, uint64x2_t);

    #[inline(always)]
    unsafe fn acc3_zero() -> Acc3 {
        // SAFETY: a plain NEON constant.
        unsafe {
            let z = vdupq_n_u64(0);
            (z, z, z)
        }
    }

    /// The two 64-bit lanes of `v` exchanged, as one `ext`. Written as
    /// `vextq_u64(v, v, 1)`, a swap whose result feeds two PMULLs is
    /// compiled into two lane duplications instead, one more instruction
    /// per product.
    #[inline(always)]
    unsafe fn swap(v: uint64x2_t) -> uint64x2_t {
        let out: uint64x2_t;
        // SAFETY: one register-to-register `ext`; no memory, stack or flags.
        unsafe {
            asm!(
                "ext {o:v}.16b, {i:v}.16b, {i:v}.16b, #8",
                i = in(vreg) v,
                o = lateout(vreg) out,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        out
    }

    /// `acc += a ⊗ b`, unreduced, with `bs` the lanes of `b` exchanged.
    #[inline(always)]
    unsafe fn acc3_mul(acc: &mut Acc3, a: uint64x2_t, b: uint64x2_t, bs: uint64x2_t) {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            acc.0 = veorq_u64(acc.0, pmull_lo(a, b));
            acc.1 = veorq_u64(acc.1, veorq_u64(pmull_lo(a, bs), pmull_hi(a, bs)));
            acc.2 = veorq_u64(acc.2, pmull_hi(a, b));
        }
    }

    /// The field element of a three-limb sum.
    #[inline(always)]
    unsafe fn to_elt3(acc: Acc3) -> Gf {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let z = vdupq_n_u64(0);
            let lo = veorq_u64(acc.0, vextq_u64::<1>(z, acc.1));
            let hi = veorq_u64(acc.2, vextq_u64::<1>(acc.1, z));
            to_elt((lo, hi))
        }
    }

    /// [`mul_red`] with the lanes of `b` exchanged handed in as `bs`, so
    /// that products by the same `b` share the swap.
    #[inline(always)]
    unsafe fn mul_red_swapped(
        a: uint64x2_t,
        b: uint64x2_t,
        bs: uint64x2_t,
        g: uint64x2_t,
        z: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let t00 = pmull_lo(a, b);
            let t11 = pmull_hi(a, b);
            let mid = veorq_u64(pmull_lo(a, bs), pmull_hi(a, bs));
            let t1 = fold_x64(mid, t11, g, z);
            fold_x64(t00, t1, g, z)
        }
    }

    /// The round sums of one column into the three-limb accumulators:
    /// `end += (w·l_end)⊗r_end`, `inf += (w·(l1⊕l0))⊗(r1⊕r0)`, or without
    /// the weight when it is `None` (the left pair carries it).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn slot3<const SEND_ONE: bool>(
        w: Option<uint64x2_t>,
        l0: uint64x2_t,
        l1: uint64x2_t,
        r0: uint64x2_t,
        r1: uint64x2_t,
        g: uint64x2_t,
        z: uint64x2_t,
        end: &mut Acc3,
        inf: &mut Acc3,
    ) {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let (mut le, re) = if SEND_ONE { (l1, r1) } else { (l0, r0) };
            let mut dl = veorq_u64(l1, l0);
            let dr = veorq_u64(r1, r0);
            if let Some(wc) = w {
                let ws = swap(wc);
                le = mul_red_swapped(le, wc, ws, g, z);
                dl = mul_red_swapped(dl, wc, ws, g, z);
            }
            acc3_mul(end, le, re, swap(re));
            acc3_mul(inf, dl, dr, swap(dr));
        }
    }

    // The kernels below keep a single set of accumulators: with three limbs
    // each, two alternating sets measured slower (they crowd the vector
    // registers that the column's values need).

    pub(crate) fn round_sums_task<const SEND_ONE: bool>(
        lo_l: &[Gf],
        hi_l: &[Gf],
        lo_r: &[Gf],
        hi_r: &[Gf],
        w: &[Gf],
    ) -> (Gf, Gf) {
        let n = w.len();
        assert!(lo_l.len() >= n && hi_l.len() >= n && lo_r.len() >= n && hi_r.len() >= n);
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, which
        // the assertion bounds by each slice's length.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let (mut end, mut inf) = (acc3_zero(), acc3_zero());
            macro_rules! column {
                ($c:expr) => {{
                    let c = $c;
                    slot3::<SEND_ONE>(
                        Some(ld(w.get_unchecked(c))),
                        ld(lo_l.get_unchecked(c)),
                        ld(hi_l.get_unchecked(c)),
                        ld(lo_r.get_unchecked(c)),
                        ld(hi_r.get_unchecked(c)),
                        g,
                        z,
                        &mut end,
                        &mut inf,
                    );
                }};
            }
            let mut c = 0usize;
            while c + 2 <= n {
                column!(c);
                column!(c + 1);
                c += 2;
            }
            if c < n {
                column!(c);
            }
            (to_elt3(end), to_elt3(inf))
        }
    }

    pub(crate) fn weigh_sums_task<const SEND_ONE: bool>(
        lo_l: &mut [Gf],
        hi_l: &mut [Gf],
        lo_r: &[Gf],
        hi_r: &[Gf],
        w: &[Gf],
    ) -> (Gf, Gf) {
        let n = w.len();
        assert!(lo_l.len() >= n && hi_l.len() >= n && lo_r.len() >= n && hi_r.len() >= n);
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, which
        // the assertion bounds by each slice's length, and a column's two
        // left entries are loaded before they are overwritten.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let (mut end, mut inf) = (acc3_zero(), acc3_zero());
            macro_rules! column {
                ($c:expr) => {{
                    let c = $c;
                    let l0 = ld(lo_l.get_unchecked(c));
                    let l1 = ld(hi_l.get_unchecked(c));
                    let r0 = ld(lo_r.get_unchecked(c));
                    let r1 = ld(hi_r.get_unchecked(c));
                    let wc = ld(w.get_unchecked(c));
                    let ws = swap(wc);
                    let (le, re) = if SEND_ONE { (l1, r1) } else { (l0, r0) };
                    let wle = mul_red_swapped(le, wc, ws, g, z);
                    let wdl = mul_red_swapped(veorq_u64(l1, l0), wc, ws, g, z);
                    // `w·l_end + w·(l1 − l0)` is the other end's `w·l`.
                    let wl_other = veorq_u64(wle, wdl);
                    let (wl0, wl1) = if SEND_ONE { (wl_other, wle) } else { (wle, wl_other) };
                    st(lo_l.get_unchecked_mut(c), wl0);
                    st(hi_l.get_unchecked_mut(c), wl1);
                    let dr = veorq_u64(r1, r0);
                    acc3_mul(&mut end, wle, re, swap(re));
                    acc3_mul(&mut inf, wdl, dr, swap(dr));
                }};
            }
            let mut c = 0usize;
            while c + 2 <= n {
                column!(c);
                column!(c + 1);
                c += 2;
            }
            if c < n {
                column!(c);
            }
            (to_elt3(end), to_elt3(inf))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fused_task<const LEFT: u8, const SEND_ONE: bool>(
        q0_l: &mut [Gf],
        q1_l: &mut [Gf],
        q2_l: &[Gf],
        q3_l: &[Gf],
        q0_r: &mut [Gf],
        q1_r: &mut [Gf],
        q2_r: &[Gf],
        q3_r: &[Gf],
        rho: &Gf,
        w: &[Gf],
    ) -> (Gf, Gf) {
        let n = w.len();
        assert!(
            q0_l.len() >= n
                && q1_l.len() >= n
                && q2_l.len() >= n
                && q3_l.len() >= n
                && q0_r.len() >= n
                && q1_r.len() >= n
                && q2_r.len() >= n
                && q3_r.len() >= n
        );
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, bounded
        // by the assertion. Each column's four quarter entries are loaded
        // before its two folded values are stored, and the stores only
        // ever target `q0`/`q1`, which no other column reads.
        unsafe {
            let (rl, rh) = prep_fixed(rho);
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let (mut end, mut inf) = (acc3_zero(), acc3_zero());
            macro_rules! column {
                ($c:expr) => {{
                    let c = $c;
                    let mut fl0 = fold1(rl, rh, g, z, ld(q0_l.get_unchecked(c)), ld(q2_l.get_unchecked(c)));
                    let mut fl1 = fold1(rl, rh, g, z, ld(q1_l.get_unchecked(c)), ld(q3_l.get_unchecked(c)));
                    let fr0 = fold1(rl, rh, g, z, ld(q0_r.get_unchecked(c)), ld(q2_r.get_unchecked(c)));
                    let fr1 = fold1(rl, rh, g, z, ld(q1_r.get_unchecked(c)), ld(q3_r.get_unchecked(c)));
                    if LEFT == super::WEIGH {
                        let wc = ld(w.get_unchecked(c));
                        let ws = swap(wc);
                        fl0 = mul_red_swapped(fl0, wc, ws, g, z);
                        fl1 = mul_red_swapped(fl1, wc, ws, g, z);
                    }
                    st(q0_l.get_unchecked_mut(c), fl0);
                    st(q1_l.get_unchecked_mut(c), fl1);
                    st(q0_r.get_unchecked_mut(c), fr0);
                    st(q1_r.get_unchecked_mut(c), fr1);
                    let wc = if LEFT == super::PLAIN { Some(ld(w.get_unchecked(c))) } else { None };
                    slot3::<SEND_ONE>(wc, fl0, fl1, fr0, fr1, g, z, &mut end, &mut inf);
                }};
            }
            let mut c = 0usize;
            while c + 2 <= n {
                column!(c);
                column!(c + 1);
                c += 2;
            }
            if c < n {
                column!(c);
            }
            (to_elt3(end), to_elt3(inf))
        }
    }

    #[cfg(test)]
    pub(crate) fn jit_sums_group(
        tab: [&[Gf]; 4],
        pat: &[[u8; 64]; 4],
        eq_t: &[Gf],
        send_one: bool,
        sums: &mut Sums,
    ) {
        assert_eq!(eq_t.len(), 64);
        assert!(tab.iter().all(|t| t.len() >= 256));
        // SAFETY: as `neon::pmull_lo`; positions are below 64 and the
        // pattern bytes index tables of at least 256 entries.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let (mut eb, mut ib) = (acc_zero(), acc_zero());
            macro_rules! column {
                ($m:expr, $end:expr, $inf:expr) => {{
                    let m = $m;
                    let l0 = ld(tab[0].get_unchecked(pat[0][m] as usize));
                    let l1 = ld(tab[1].get_unchecked(pat[1][m] as usize));
                    let r0 = ld(tab[2].get_unchecked(pat[2][m] as usize));
                    let r1 = ld(tab[3].get_unchecked(pat[3][m] as usize));
                    slot(ld(eq_t.get_unchecked(m)), l0, l1, r0, r1, send_one, g, z, $end, $inf);
                }};
            }
            let mut m = 0usize;
            while m < 64 {
                column!(m, &mut sums.end, &mut sums.inf);
                column!(m + 1, &mut eb, &mut ib);
                m += 2;
            }
            acc_add(&mut sums.end, eb);
            acc_add(&mut sums.inf, ib);
        }
    }

    /// The weight preprocessed for the fixed-scalar multiply
    /// ([`prep_fixed`]): the words of `rl = [R0.lo, R1.lo]`, then those of
    /// `rh = [R0.hi, R1.hi]`, with `R0` the weight and `R1 = X^64·R0`.
    #[derive(Clone, Copy)]
    #[repr(C, align(16))]
    pub(crate) struct ColWeight([u64; 4]);

    impl ColWeight {
        pub(crate) fn new(w: &Gf) -> Self {
            // SAFETY: as `neon::pmull_lo`; `out` holds the four words of
            // the two vectors.
            unsafe {
                let (rl, rh) = prep_fixed(w);
                let mut out = [0u64; 4];
                vst1q_u64(out.as_mut_ptr(), rl);
                vst1q_u64(out.as_mut_ptr().add(2), rh);
                Self(out)
            }
        }

        /// The `(rl, rh)` operands of [`mul_fixed_wide`], each loaded whole.
        #[inline(always)]
        unsafe fn load(&self) -> (uint64x2_t, uint64x2_t) {
            // SAFETY: four valid words.
            unsafe {
                (
                    whole(vld1q_u64(self.0.as_ptr())),
                    whole(vld1q_u64(self.0.as_ptr().add(2))),
                )
            }
        }
    }

    /// `v`, held whole in one register. A fixed-scalar product reads one
    /// lane of each prepared vector per PMULL, and left alone the compiler
    /// loads every lane on its own (`ldr d` and `ld1r`: four loads per
    /// weight); the empty `asm!` takes the full register, so a weight is
    /// one pair of 16-byte loads.
    #[inline(always)]
    fn whole(mut v: uint64x2_t) -> uint64x2_t {
        // SAFETY: the template is empty: no instruction, no memory access.
        unsafe {
            core::arch::asm!("/* {0:v} */", inout(vreg) v, options(pure, nomem, nostack, preserves_flags));
        }
        v
    }

    /// `a ⊕ b ⊕ c`, one EOR3 where the target has it.
    #[inline(always)]
    pub(super) unsafe fn xor3(a: uint64x2_t, b: uint64x2_t, c: uint64x2_t) -> uint64x2_t {
        #[cfg(target_feature = "sha3")]
        // SAFETY: the `sha3` feature is enabled for the whole build.
        unsafe {
            core::arch::aarch64::veor3q_u64(a, b, c)
        }
        #[cfg(not(target_feature = "sha3"))]
        // SAFETY: as `xor3_two_eors`.
        unsafe {
            xor3_two_eors(a, b, c)
        }
    }

    /// [`xor3`] without EOR3, for targets without `sha3`; compiled on every
    /// target so that the tests compare it with EOR3.
    #[cfg_attr(target_feature = "sha3", allow(dead_code))]
    #[inline(always)]
    pub(super) unsafe fn xor3_two_eors(a: uint64x2_t, b: uint64x2_t, c: uint64x2_t) -> uint64x2_t {
        // SAFETY: plain NEON XORs.
        unsafe { veorq_u64(a, veorq_u64(b, c)) }
    }

    /// `slot` with the weight preprocessed: the same reduced `w·l`
    /// values, by the fixed-scalar multiply.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn slot_fixed(
        w: (uint64x2_t, uint64x2_t),
        l0: uint64x2_t,
        l1: uint64x2_t,
        r0: uint64x2_t,
        r1: uint64x2_t,
        send_one: bool,
        g: uint64x2_t,
        z: uint64x2_t,
        end: &mut Acc,
        inf: &mut Acc,
    ) {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
            let el = mul_fixed(le, w.0, w.1, g, z);
            acc_add(end, clmul_256(el, re));
            let ed = mul_fixed(veorq_u64(l1, l0), w.0, w.1, g, z);
            acc_add(inf, clmul_256(ed, veorq_u64(r1, r0)));
        }
    }

    /// Three 256-entry tables of unreduced accumulators, flat `[u64; 4]`
    /// words: `end`, then `inf_lo`, then `inf_hi`. An accumulator is a sum
    /// of fixed-scalar products in their `(t_lo, t_mid)` form
    /// ([`mul_fixed_wide`]), of value `t_lo + X^64·t_mid`.
    pub(crate) struct SumBuckets {
        data: Vec<[u64; 4]>,
    }

    impl SumBuckets {
        pub(crate) fn new() -> Self {
            Self {
                data: vec![[0u64; 4]; 3 * 256],
            }
        }

        pub(crate) fn clear(&mut self) {
            self.data.fill([0u64; 4]);
        }
    }

    /// The four partial products of `a` times a prepared weight `(wl, wh)`,
    /// `[p0, p1, p2, p3]` with `t_lo = p0 ⊕ p1` and `t_mid = p2 ⊕ p3`: the
    /// product of [`mul_fixed_wide`], before its two XORs.
    #[inline(always)]
    fn fixed_parts(a: uint64x2_t, wl: uint64x2_t, wh: uint64x2_t) -> [uint64x2_t; 4] {
        [pmull_lo(a, wl), pmull_hi(a, wl), pmull_lo(a, wh), pmull_hi(a, wh)]
    }

    /// `bucket[idx] ^= (t_lo, t_mid)` on the flat word array, for the
    /// [`fixed_parts`] `p` of one product: two EOR3s.
    ///
    /// # Safety
    /// `base` must point to a table of 256 buckets of four `u64` words each,
    /// valid for reads and writes, and `idx` must be below 256.
    #[inline(always)]
    unsafe fn bucket_add(base: *mut u64, idx: usize, p: [uint64x2_t; 4]) {
        // SAFETY: by the contract above, the four words of bucket `idx`,
        // `base + 4·idx .. base + 4·idx + 4`, lie inside the table.
        unsafe {
            let q = base.add(4 * idx);
            vst1q_u64(q, xor3(vld1q_u64(q), p[0], p[1]));
            vst1q_u64(q.add(2), xor3(vld1q_u64(q.add(2)), p[2], p[3]));
        }
    }

    /// The weight is the fixed operand of both products of a term (four
    /// PMULLs each, no operand shuffles), which stay in their unreduced
    /// `(t_lo, t_mid)` form in the buckets. The endpoint corner is the same
    /// for the whole round, so each choice has its own loop.
    pub(crate) fn jit_bucket_group(
        tab_o: [&[Gf]; 2],
        pat: &[[u8; 64]; 4],
        eq_t: &[ColWeight],
        send_one: bool,
        bk: &mut SumBuckets,
    ) {
        if send_one {
            bucket_group::<true>(tab_o, pat, eq_t, bk)
        } else {
            bucket_group::<false>(tab_o, pat, eq_t, bk)
        }
    }

    /// [`jit_bucket_group`] for a fixed endpoint corner (`SEND_ONE`: E_hi).
    #[inline(always)]
    fn bucket_group<const SEND_ONE: bool>(
        tab_o: [&[Gf]; 2],
        pat: &[[u8; 64]; 4],
        eq_t: &[ColWeight],
        bk: &mut SumBuckets,
    ) {
        assert_eq!(eq_t.len(), 64);
        assert!(tab_o[0].len() >= 256 && tab_o[1].len() >= 256);
        assert_eq!(bk.data.len(), 3 * 256);
        // SAFETY: as `neon::pmull_lo`; every byte index lands inside a
        // 256-entry table and positions are below 64.
        unsafe {
            let base = bk.data.as_mut_ptr().cast::<u64>();
            let end = base;
            let inf_lo = base.add(4 * 256);
            let inf_hi = base.add(8 * 256);
            for m in 0..64 {
                let (a_lo, a_hi) = (pat[0][m] as usize, pat[1][m] as usize);
                let o_lo = ld(tab_o[0].get_unchecked(pat[2][m] as usize));
                let o_hi = ld(tab_o[1].get_unchecked(pat[3][m] as usize));
                let (wl, wh) = eq_t.get_unchecked(m).load();
                let (a_end, o_end) = if SEND_ONE { (a_hi, o_hi) } else { (a_lo, o_lo) };
                bucket_add(end, a_end, fixed_parts(o_end, wl, wh));
                let d = fixed_parts(veorq_u64(o_hi, o_lo), wl, wh);
                bucket_add(inf_lo, a_lo, d);
                bucket_add(inf_hi, a_hi, d);
            }
        }
    }

    pub(crate) fn jit_bucket_finish(tab_e: [&[Gf]; 2], send_one: bool, bk: &SumBuckets) -> (Gf, Gf) {
        assert!(tab_e[0].len() >= 256 && tab_e[1].len() >= 256);
        assert_eq!(bk.data.len(), 3 * 256);
        // SAFETY: as `neon::pmull_lo`; indices below 256.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            // A bucket's `t_mid` is below `X^127`, so one fold reduces it.
            let contract = |t: &[Gf], table: &[[u64; 4]]| -> Acc {
                let mut acc_a = acc_zero();
                let mut acc_b = acc_zero();
                let mut a = 0usize;
                while a < 256 {
                    let e0 = table.get_unchecked(a);
                    let v0 = fold_x64(vld1q_u64(e0.as_ptr()), vld1q_u64(e0.as_ptr().add(2)), g, z);
                    acc_add(&mut acc_a, clmul_256(ld(t.get_unchecked(a)), v0));
                    let e1 = table.get_unchecked(a + 1);
                    let v1 = fold_x64(vld1q_u64(e1.as_ptr()), vld1q_u64(e1.as_ptr().add(2)), g, z);
                    acc_add(&mut acc_b, clmul_256(ld(t.get_unchecked(a + 1)), v1));
                    a += 2;
                }
                acc_add(&mut acc_a, acc_b);
                acc_a
            };
            let t_end = if send_one { tab_e[1] } else { tab_e[0] };
            let end = contract(t_end, &bk.data[..256]);
            let mut inf = contract(tab_e[0], &bk.data[256..512]);
            acc_add(&mut inf, contract(tab_e[1], &bk.data[512..768]));
            (to_elt(end), to_elt(inf))
        }
    }

    /// The sum of the sixteen `(t_lo, t_mid)` buckets `table[index(i)]`,
    /// two at a time, folded once (reduction is `F₂`-linear). Indices must
    /// be below `table.len()`.
    #[inline(always)]
    unsafe fn bucket_marginal(
        table: &[[u64; 4]],
        index: impl Fn(usize) -> usize,
        g: uint64x2_t,
        z: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`; the caller bounds the indices.
        unsafe {
            let at = |i: usize| -> (uint64x2_t, uint64x2_t) {
                let e = table.get_unchecked(index(i));
                (vld1q_u64(e.as_ptr()), vld1q_u64(e.as_ptr().add(2)))
            };
            let (mut l, mut m) = at(0);
            for i in (1..15).step_by(2) {
                let (a, b) = (at(i), at(i + 1));
                l = xor3(l, a.0, b.0);
                m = xor3(m, a.1, b.1);
            }
            let last = at(15);
            fold_x64(veorq_u64(l, last.0), veorq_u64(m, last.1), g, z)
        }
    }

    /// Each marginal is folded once and multiplied by its table entry.
    pub(crate) fn jit_bucket_finish_nibbles(
        tab_e: [&[Gf]; 2],
        send_one: bool,
        bk: &SumBuckets,
    ) -> (Gf, Gf) {
        assert!(tab_e[0].len() >= 256 && tab_e[1].len() >= 256);
        assert_eq!(bk.data.len(), 3 * 256);
        // SAFETY: as `neon::pmull_lo`; indices below 256.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let contract = |t: &[Gf], table: &[[u64; 4]]| -> Acc {
                let mut acc_a = acc_zero();
                let mut acc_b = acc_zero();
                for x in 0..16 {
                    let lo = bucket_marginal(table, |y| x | (y << 4), g, z);
                    acc_add(&mut acc_a, clmul_256(ld(t.get_unchecked(x)), lo));
                }
                let t0 = ld(t.get_unchecked(0));
                for y in 1..16 {
                    let hi = bucket_marginal(table, |x| x | (y << 4), g, z);
                    let weight = veorq_u64(ld(t.get_unchecked(y << 4)), t0);
                    acc_add(&mut acc_b, clmul_256(weight, hi));
                }
                acc_add(&mut acc_a, acc_b);
                acc_a
            };
            let t_end = if send_one { tab_e[1] } else { tab_e[0] };
            let end = contract(t_end, &bk.data[..256]);
            let mut inf = contract(tab_e[0], &bk.data[256..512]);
            acc_add(&mut inf, contract(tab_e[1], &bk.data[512..768]));
            (to_elt(end), to_elt(inf))
        }
    }

    /// The endpoint corner is the same for the whole round, so each choice
    /// has its own loop.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_fold_group<const PRE_SCALED: bool, const WEIGH_LEFT: bool>(
        tab: [&[Gf]; 8],
        pat: &[[u8; 64]; 8],
        rho: &Gf,
        eq_t: &[ColWeight],
        send_one: bool,
        out_l: [&mut [MaybeUninit<Gf>]; 2],
        out_r: [&mut [MaybeUninit<Gf>]; 2],
        sums: &mut Sums,
    ) {
        if send_one {
            fold_group::<PRE_SCALED, WEIGH_LEFT, true>(tab, pat, rho, eq_t, out_l, out_r, sums)
        } else {
            fold_group::<PRE_SCALED, WEIGH_LEFT, false>(tab, pat, rho, eq_t, out_l, out_r, sums)
        }
    }

    /// [`jit_fold_group`] for a fixed endpoint corner (`SEND_ONE`: the
    /// folded pair's second entry).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn fold_group<const PRE_SCALED: bool, const WEIGH_LEFT: bool, const SEND_ONE: bool>(
        tab: [&[Gf]; 8],
        pat: &[[u8; 64]; 8],
        rho: &Gf,
        eq_t: &[ColWeight],
        out_l: [&mut [MaybeUninit<Gf>]; 2],
        out_r: [&mut [MaybeUninit<Gf>]; 2],
        sums: &mut Sums,
    ) {
        assert_eq!(eq_t.len(), 64);
        assert!(tab.iter().all(|t| t.len() >= 256));
        let [out_l0, out_l1] = out_l;
        let [out_r0, out_r1] = out_r;
        let width = out_l0.len();
        assert!(width <= 64 && out_l1.len() == width && out_r0.len() == width && out_r1.len() == width);
        // SAFETY: as `jit_sums_group`; a store's column is checked
        // against `width` (never taken for a full group).
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let (rl, rh) = if PRE_SCALED { (z, z) } else { prep_fixed(rho) };
            let combine = |v0, v1| {
                if PRE_SCALED { veorq_u64(v0, v1) } else { fold1(rl, rh, g, z, v0, v1) }
            };
            let (mut eb, mut ib) = (acc_zero(), acc_zero());
            macro_rules! column {
                ($m:expr, $end:expr, $inf:expr) => {{
                    let m = $m;
                    let c = super::col_of(m);
                    if c < width {
                        let v = |i: usize| ld(tab[i].get_unchecked(pat[i][m] as usize));
                        let mut fl0 = combine(v(0b000), v(0b010));
                        let mut fl1 = combine(v(0b001), v(0b011));
                        let fr0 = combine(v(0b100), v(0b110));
                        let fr1 = combine(v(0b101), v(0b111));
                        let wm = eq_t.get_unchecked(m).load();
                        if WEIGH_LEFT {
                            fl0 = mul_fixed(fl0, wm.0, wm.1, g, z);
                            fl1 = mul_fixed(fl1, wm.0, wm.1, g, z);
                        }
                        st_uninit(out_l0.get_unchecked_mut(c), fl0);
                        st_uninit(out_l1.get_unchecked_mut(c), fl1);
                        st_uninit(out_r0.get_unchecked_mut(c), fr0);
                        st_uninit(out_r1.get_unchecked_mut(c), fr1);
                        if WEIGH_LEFT {
                            slot_weighted(fl0, fl1, fr0, fr1, SEND_ONE, $end, $inf);
                        } else {
                            slot_fixed(wm, fl0, fl1, fr0, fr1, SEND_ONE, g, z, $end, $inf);
                        }
                    }
                }};
            }
            let mut m = 0usize;
            while m < 64 {
                column!(m, &mut sums.end, &mut sums.inf);
                column!(m + 1, &mut eb, &mut ib);
                m += 2;
            }
            acc_add(&mut sums.end, eb);
            acc_add(&mut sums.inf, ib);
        }
    }

    pub(crate) fn scale_in_place(values: &mut [Gf], scalar: &Gf) {
        // SAFETY: as `neon::pmull_lo`; every index is bounded by `values`.
        unsafe {
            let (rl, rh) = prep_fixed(scalar);
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let mut i = 0usize;
            while i + 2 <= values.len() {
                let p0 = mul_fixed(ld(values.get_unchecked(i)), rl, rh, g, z);
                let p1 = mul_fixed(ld(values.get_unchecked(i + 1)), rl, rh, g, z);
                st(values.get_unchecked_mut(i), p0);
                st(values.get_unchecked_mut(i + 1), p1);
                i += 2;
            }
            if i < values.len() {
                let p = mul_fixed(ld(values.get_unchecked(i)), rl, rh, g, z);
                st(values.get_unchecked_mut(i), p);
            }
        }
    }

    /// Per table, the sixteen products of the low row stay in registers;
    /// row `y` is read for its `T[y << 4]` (rows after `y` are still
    /// unscaled), and its sixteen entries are written once.
    pub(crate) fn scale_nibble_tables(values: &mut [Gf], scalar: &Gf) {
        assert_eq!(values.len() % 256, 0);
        // SAFETY: as `neon::pmull_lo`; every index is below `values.len()`,
        // a multiple of 256.
        unsafe {
            let (rl, rh) = prep_fixed(scalar);
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            for table in values.chunks_exact_mut(256) {
                let t0 = ld(table.get_unchecked(0));
                let lo: [uint64x2_t; 16] =
                    std::array::from_fn(|x| mul_fixed(ld(table.get_unchecked(x)), rl, rh, g, z));
                for (x, &l) in lo.iter().enumerate() {
                    st(table.get_unchecked_mut(x), l);
                }
                for y in 1..16 {
                    let h = mul_fixed(veorq_u64(ld(table.get_unchecked(16 * y)), t0), rl, rh, g, z);
                    for (x, &l) in lo.iter().enumerate() {
                        st(table.get_unchecked_mut(16 * y + x), veorq_u64(l, h));
                    }
                }
            }
        }
    }

    /// The sixteen `lo` entries stay in registers; each `hi` entry is
    /// added to all of them and the row stored, four entries (one 64-byte
    /// line) after another.
    pub(crate) fn outer_sum_256(lo: &[Gf; 16], hi: &[Gf; 16], out: &mut [MaybeUninit<Gf>]) {
        assert_eq!(out.len(), 256);
        // SAFETY: plain NEON loads, XORs and stores; slot `16y + x` is
        // below the 256 entries the assertion gives `out`.
        unsafe {
            let l: [uint64x2_t; 16] = std::array::from_fn(|x| ld(&lo[x]));
            for (y, hy) in hi.iter().enumerate() {
                let h = ld(hy);
                for (x, &lx) in l.iter().enumerate() {
                    st_uninit(out.get_unchecked_mut(16 * y + x), veorq_u64(lx, h));
                }
            }
        }
    }

    pub(crate) fn fold_into(lo: &mut [Gf], hi: &[Gf], rho: &Gf) {
        let n = lo.len();
        assert_eq!(hi.len(), n);
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, the
        // length of both slices.
        unsafe {
            let (rl, rh) = prep_fixed(rho);
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            for i in 0..n {
                let folded = fold1(rl, rh, g, z, ld(lo.get_unchecked(i)), ld(hi.get_unchecked(i)));
                st(lo.get_unchecked_mut(i), folded);
            }
        }
    }

    pub(crate) fn multiply_reversed(values: &mut [Gf], weights: &[Gf]) {
        let n = values.len();
        assert_eq!(weights.len(), n);
        // SAFETY: as `neon::pmull_lo`; `i` and `n − 1 − i` are below `n`,
        // the length of both slices.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            for i in 0..n {
                let product = mul_red(ld(weights.get_unchecked(n - 1 - i)), ld(values.get_unchecked(i)), g, z);
                st(values.get_unchecked_mut(i), product);
            }
        }
    }

    pub(crate) fn jit_product_group(tab: [&[Gf]; 2], pat: &[[u8; 64]; 2], out: &mut [MaybeUninit<Gf>]) {
        let width = out.len();
        assert!(width <= 64);
        assert!(tab[0].len() >= 256 && tab[1].len() >= 256);
        // SAFETY: as `jit_sums_group`; stores are checked against `width`.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            for m in 0..64 {
                let c = super::col_of(m);
                if c < width {
                    let a = ld(tab[0].get_unchecked(pat[0][m] as usize));
                    let b = ld(tab[1].get_unchecked(pat[1][m] as usize));
                    st_uninit(out.get_unchecked_mut(c), mul_red(a, b, g, z));
                }
            }
        }
    }

    pub(crate) fn product_into(a: &[Gf], b: &[Gf], out: &mut [MaybeUninit<Gf>]) {
        let n = out.len();
        assert!(a.len() >= n && b.len() >= n);
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, bounded
        // by the assertion and `out`'s length.
        unsafe {
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            let mut i = 0usize;
            while i + 2 <= n {
                let p0 = mul_red(ld(a.get_unchecked(i)), ld(b.get_unchecked(i)), g, z);
                let p1 = mul_red(ld(a.get_unchecked(i + 1)), ld(b.get_unchecked(i + 1)), g, z);
                st_uninit(out.get_unchecked_mut(i), p0);
                st_uninit(out.get_unchecked_mut(i + 1), p1);
                i += 2;
            }
            if i < n {
                let p = mul_red(ld(a.get_unchecked(i)), ld(b.get_unchecked(i)), g, z);
                st_uninit(out.get_unchecked_mut(i), p);
            }
        }
    }

    /// The byte indices of positions `8i..8i + 8` as one word, position
    /// `8i + k`'s at bits `8k..8k + 8`. The scatters are bound by their
    /// loads and stores, so the eight indices come in with one load and are
    /// taken apart with shifts instead of costing a byte load each.
    #[inline(always)]
    fn index_word(idx: &[u8; 64], i: usize) -> u64 {
        let (words, _) = idx.as_chunks::<8>();
        u64::from_le_bytes(words[i])
    }

    pub(crate) fn scatter_add(bucket: &mut [Gf], idx: &[u8; 64], eq_t: &[Gf]) {
        assert_eq!(eq_t.len(), 64);
        assert!(bucket.len() >= 256);
        // SAFETY: `Gf` is `repr(C, align(16))` with exactly two `u64` limbs
        // and no padding (as `Gf128::as_words` relies on), so the bucket is
        // a valid `2·256`-word array; every byte index lands inside it, and
        // positions are below 64.
        unsafe {
            let base = bucket.as_mut_ptr().cast::<u64>();
            for i in 0..8 {
                let word = index_word(idx, i);
                for k in 0..8 {
                    let p = base.add(2 * ((word >> (8 * k)) & 0xFF) as usize);
                    let e = ld(eq_t.get_unchecked(8 * i + k));
                    vst1q_u64(p, veorq_u64(vld1q_u64(p), e));
                }
            }
        }
    }

    pub(crate) fn scatter_add4(buckets: [&mut [Gf]; 4], idx: &[[u8; 64]; 4], eq_t: &[Gf]) {
        assert_eq!(eq_t.len(), 64);
        assert!(buckets.iter().all(|b| b.len() >= 256));
        // SAFETY: as `scatter_add`, for four distinct buckets (four `&mut`).
        unsafe {
            let base: [*mut u64; 4] = buckets.map(|b| b.as_mut_ptr().cast::<u64>());
            for i in 0..8 {
                let words: [u64; 4] = std::array::from_fn(|j| index_word(&idx[j], i));
                for k in 0..8 {
                    let e = ld(eq_t.get_unchecked(8 * i + k));
                    for j in 0..4 {
                        let p = base[j].add(2 * ((words[j] >> (8 * k)) & 0xFF) as usize);
                        vst1q_u64(p, veorq_u64(vld1q_u64(p), e));
                    }
                }
            }
        }
    }

    pub(crate) fn dot(a: &[Gf], b: &[Gf]) -> Gf {
        let n = a.len();
        assert_eq!(b.len(), n);
        // SAFETY: as `neon::pmull_lo`; indices below `n`.
        unsafe {
            let mut ia = acc_zero();
            let mut ib = acc_zero();
            let mut k = 0usize;
            while k + 2 <= n {
                acc_add(&mut ia, clmul_256(ld(a.get_unchecked(k)), ld(b.get_unchecked(k))));
                acc_add(&mut ib, clmul_256(ld(a.get_unchecked(k + 1)), ld(b.get_unchecked(k + 1))));
                k += 2;
            }
            if k < n {
                acc_add(&mut ia, clmul_256(ld(a.get_unchecked(k)), ld(b.get_unchecked(k))));
            }
            acc_add(&mut ia, ib);
            to_elt(ia)
        }
    }

    pub(crate) fn contract(t_e: &[Gf], t_o: &[Gf], bucket: &[Gf]) -> Gf {
        let n = t_e.len();
        assert_eq!(t_o.len(), n);
        assert!(bucket.len() >= n * n);
        // SAFETY: as `neon::pmull_lo`; indices bounded by the assertions.
        unsafe {
            let mut acc = acc_zero();
            for a in 0..n {
                let row = bucket.get_unchecked(a * n..(a + 1) * n);
                let mut ia = acc_zero();
                let mut ib = acc_zero();
                let mut b = 0usize;
                while b + 2 <= n {
                    acc_add(&mut ia, clmul_256(ld(t_o.get_unchecked(b)), ld(row.get_unchecked(b))));
                    acc_add(
                        &mut ib,
                        clmul_256(ld(t_o.get_unchecked(b + 1)), ld(row.get_unchecked(b + 1))),
                    );
                    b += 2;
                }
                if b < n {
                    acc_add(&mut ia, clmul_256(ld(t_o.get_unchecked(b)), ld(row.get_unchecked(b))));
                }
                acc_add(&mut ia, ib);
                let inner = reduce_256(ia.0, ia.1);
                acc_add(&mut acc, clmul_256(ld(t_e.get_unchecked(a)), inner));
            }
            to_elt(acc)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads back buffers the kernels filled (every slot was written).
    fn init(v: &[Vec<MaybeUninit<Gf>>]) -> Vec<Vec<Gf>> {
        v.iter()
            .map(|row| row.iter().map(|x| unsafe { x.assume_init() }).collect())
            .collect()
    }

    /// The weights as the kernels take them, and as their portable twins do.
    fn weights(w: &[Gf]) -> Vec<ColWeight> {
        w.iter().map(ColWeight::new).collect()
    }

    fn portable_weights(w: &[Gf]) -> Vec<generic::ColWeight> {
        w.iter().map(generic::ColWeight::new).collect()
    }

    pub(super) fn elements(n: usize, seed: u64) -> Vec<Gf> {
        let mut state = seed | 1;
        (0..n)
            .map(|_| {
                let mut next = || {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state
                };
                Gf::from_polynomial_words([next(), next()])
            })
            .collect()
    }

    #[test]
    fn round_sums_matches_the_reference() {
        for n in [1usize, 2, 3, 7, 64, 65, 200] {
            let lo_l = elements(n, 11);
            let hi_l = elements(n, 12);
            let lo_r = elements(n, 13);
            let hi_r = elements(n, 14);
            let w = elements(n, 15);
            let args = (&lo_l[..], &hi_l[..], &lo_r[..], &hi_r[..], &w[..]);
            for send_one in [false, true] {
                let (got, want) = if send_one {
                    (
                        round_sums_task::<true>(args.0, args.1, args.2, args.3, args.4),
                        generic::round_sums_task::<true>(args.0, args.1, args.2, args.3, args.4),
                    )
                } else {
                    (
                        round_sums_task::<false>(args.0, args.1, args.2, args.3, args.4),
                        generic::round_sums_task::<false>(args.0, args.1, args.2, args.3, args.4),
                    )
                };
                assert_eq!(got, want, "n {n} send_one {send_one}");
                // And the dispatcher over a whole region.
                let region = round_sums(
                    args.0,
                    args.1,
                    args.2,
                    args.3,
                    Weights {
                        eq_c: &w,
                        eq_y: &[Gf::one()],
                    },
                    send_one,
                );
                assert_eq!(region, want, "region n {n} send_one {send_one}");
            }
        }
    }

    /// The first round that weighs the left half gives the plain round's
    /// sums and leaves `eq_c[c]·l` in the left half, task by task and over
    /// a region of several rows.
    #[test]
    fn weighing_round_sums_match_the_plain_ones() {
        for n in [1usize, 2, 3, 7, 64, 65, 200] {
            let lo_l = elements(n, 200);
            let hi_l = elements(n, 201);
            let lo_r = elements(n, 202);
            let hi_r = elements(n, 203);
            let w = elements(n, 204);
            let weigh = |v: &[Gf]| -> Vec<Gf> { v.iter().zip(w.iter().cycle()).map(|(&x, &wc)| wc * x).collect() };
            for send_one in [false, true] {
                let plain = if send_one {
                    generic::round_sums_task::<true>(&lo_l, &hi_l, &lo_r, &hi_r, &w)
                } else {
                    generic::round_sums_task::<false>(&lo_l, &hi_l, &lo_r, &hi_r, &w)
                };
                for portable in [false, true] {
                    let (mut a0, mut a1) = (lo_l.clone(), hi_l.clone());
                    let (b0, b1) = (&lo_r[..], &hi_r[..]);
                    let sums = match (portable, send_one) {
                        (false, false) => weigh_sums_task::<false>(&mut a0, &mut a1, b0, b1, &w),
                        (false, true) => weigh_sums_task::<true>(&mut a0, &mut a1, b0, b1, &w),
                        (true, false) => generic::weigh_sums_task::<false>(&mut a0, &mut a1, b0, b1, &w),
                        (true, true) => generic::weigh_sums_task::<true>(&mut a0, &mut a1, b0, b1, &w),
                    };
                    let label = format!("n {n} send_one {send_one} portable {portable}");
                    assert_eq!(sums, plain, "{label}");
                    assert_eq!((a0, a1), (weigh(&lo_l), weigh(&hi_l)), "stores {label}");
                }
                // Three rows of `n` columns.
                let rows = elements(3, 205);
                let tall = |seed: u64| elements(3 * n, seed);
                let (lo_l, hi_l, lo_r, hi_r) = (tall(206), tall(207), tall(208), tall(209));
                let weights = Weights {
                    eq_c: &w,
                    eq_y: &rows,
                };
                let want = round_sums(&lo_l, &hi_l, &lo_r, &hi_r, weights, send_one);
                let (mut a0, mut a1) = (lo_l.clone(), hi_l.clone());
                let got = round_sums_weigh(&mut a0, &mut a1, &lo_r, &hi_r, weights, send_one);
                assert_eq!(got, want, "region n {n} send_one {send_one}");
                assert_eq!((a0, a1), (weigh(&lo_l), weigh(&hi_l)), "region stores n {n}");
            }
        }
    }

    #[cfg(feature = "parallel")]
    #[test]
    fn cyclic_dense_rows_match_scalar_folds_and_sums() {
        check_dense_row_grains(32, 2048, &[1, 16]);
    }

    #[cfg(feature = "parallel")]
    #[test]
    fn virtual_shard_dense_rows_match_scalar_folds_and_sums_with_tails() {
        // Both kernels exceed 4 MiB at 64 rows. The odd column width also
        // exercises SIMD tails while the twelve-worker default owns shards.
        check_dense_row_grains(64, 1025, &[1]);
    }

    #[cfg(feature = "parallel")]
    #[test]
    fn fallback_dense_row_grains_match_scalar_folds_and_sums_with_tails() {
        // Above the matrix threshold, with neither row count divisible by
        // the worker count nor column width divisible by the SIMD width.
        check_dense_row_grains(259, 129, &[1, 2, 4, 8, 16]);
    }

    #[cfg(feature = "parallel")]
    fn check_dense_row_grains(rows: usize, cols: usize, grains: &[usize]) {
        let len = rows * cols;
        let l: [Vec<Gf>; 4] = std::array::from_fn(|i| elements(len, 100 + i as u64));
        let r: [Vec<Gf>; 4] = std::array::from_fn(|i| elements(len, 110 + i as u64));
        let eq_c = elements(cols, 120);
        let eq_y = elements(rows, 121);
        let rho = elements(1, 122)[0];
        let w = Weights {
            eq_c: &eq_c,
            eq_y: &eq_y,
        };
        let pools: Vec<_> = [1, 4, 8, 12, 16]
            .into_iter()
            .map(|workers| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(workers)
                    .build()
                    .unwrap()
            })
            .collect();
        for send_one in [false, true] {
            let mut plain_sums = (Gf::zero(), Gf::zero());
            for i in 0..len {
                let weight = eq_c[i % cols] * eq_y[i / cols];
                let end = usize::from(send_one);
                plain_sums.0 += weight * l[end][i] * r[end][i];
                plain_sums.1 += weight * (l[1][i] - l[0][i]) * (r[1][i] - r[0][i]);
            }
            for pool in &pools {
                pool.install(|| {
                    assert_eq!(
                        round_sums(&l[0], &l[1], &r[0], &r[1], w, send_one),
                        plain_sums
                    );
                });
            }
            for left in [Left::Plain, Left::Weigh, Left::Weighted] {
                let mut input_l = l.clone();
                if left == Left::Weighted {
                    for quarter in &mut input_l {
                        for (i, value) in quarter.iter_mut().enumerate() {
                            *value = *value * eq_c[i % cols];
                        }
                    }
                }
                let mut want_l = input_l.clone();
                let mut want_r = r.clone();
                let mut want_sums = (Gf::zero(), Gf::zero());
                for i in 0..len {
                    let a0 = input_l[0][i] + rho * (input_l[2][i] - input_l[0][i]);
                    let a1 = input_l[1][i] + rho * (input_l[3][i] - input_l[1][i]);
                    let b0 = r[0][i] + rho * (r[2][i] - r[0][i]);
                    let b1 = r[1][i] + rho * (r[3][i] - r[1][i]);
                    let weight = eq_y[i / cols]
                        * if left == Left::Weighted {
                            Gf::one()
                        } else {
                            eq_c[i % cols]
                        };
                    let (a, b) = if send_one { (a1, b1) } else { (a0, b0) };
                    want_sums.0 += weight * a * b;
                    want_sums.1 += weight * (a1 - a0) * (b1 - b0);
                    let out_weight = if left == Left::Weigh {
                        eq_c[i % cols]
                    } else {
                        Gf::one()
                    };
                    want_l[0][i] = a0 * out_weight;
                    want_l[1][i] = a1 * out_weight;
                    want_r[0][i] = b0;
                    want_r[1][i] = b1;
                }
                for pool in &pools {
                    pool.install(|| {
                        for &grain in grains {
                            super::super::row_dispatch::with_grain(grain, || {
                                let [mut a0, mut a1, a2, a3] = input_l.clone();
                                let [mut b0, mut b1, b2, b3] = r.clone();
                                let got = fused_fold_round(
                                    &mut a0, &mut a1, &a2, &a3, &mut b0, &mut b1, &b2, &b3, rho, w,
                                    send_one, left,
                                );
                                assert_eq!(
                                    got, want_sums,
                                    "grain={grain}, rows={rows}, cols={cols}"
                                );
                                assert_eq!([a0, a1, a2, a3], want_l);
                                assert_eq!([b0, b1, b2, b3], want_r);
                            });
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn fused_task_matches_fold_then_round() {
        for n in [1usize, 2, 3, 7, 64, 65, 200] {
            for send_one in [false, true] {
                let q_l: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 20 + i)).collect();
                let q_r: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 30 + i)).collect();
                let w = elements(n, 40);
                let rho = elements(1, 41)[0];
                let got = run_fused::<PLAIN>(&q_l, &q_r, &rho, &w, send_one, false);
                let want = run_fused::<PLAIN>(&q_l, &q_r, &rho, &w, send_one, true);
                assert_eq!(got, want, "n {n} send_one {send_one}");
            }
        }
    }

    /// One fused task over copies of the quarters: its sums and the four
    /// quarters afterwards (the first two of each half folded).
    fn run_fused<const LEFT: u8>(
        q_l: &[Vec<Gf>],
        q_r: &[Vec<Gf>],
        rho: &Gf,
        w: &[Gf],
        send_one: bool,
        portable: bool,
    ) -> ((Gf, Gf), Vec<Vec<Gf>>, Vec<Vec<Gf>>) {
        let (mut l, mut r) = (q_l.to_vec(), q_r.to_vec());
        let (a0, rest) = l.split_at_mut(1);
        let (a1, rest) = rest.split_at_mut(1);
        let (b0, rest_r) = r.split_at_mut(1);
        let (b1, rest_r) = rest_r.split_at_mut(1);
        let (a0, a1, a2, a3) = (&mut a0[0][..], &mut a1[0][..], &rest[0][..], &rest[1][..]);
        let (b0, b1, b2, b3) = (&mut b0[0][..], &mut b1[0][..], &rest_r[0][..], &rest_r[1][..]);
        let sums = match (portable, send_one) {
            (true, false) => generic::fused_task::<LEFT, false>(a0, a1, a2, a3, b0, b1, b2, b3, rho, w),
            (true, true) => generic::fused_task::<LEFT, true>(a0, a1, a2, a3, b0, b1, b2, b3, rho, w),
            (false, false) => fused_task::<LEFT, false>(a0, a1, a2, a3, b0, b1, b2, b3, rho, w),
            (false, true) => fused_task::<LEFT, true>(a0, a1, a2, a3, b0, b1, b2, b3, rho, w),
        };
        (sums, l, r)
    }

    /// Weighing the left half in a fused round, or carrying it weighed,
    /// gives the plain round's sums, and leaves `w·l` where the plain round
    /// leaves `l`.
    #[test]
    fn weighted_fused_tasks_match_the_plain_one() {
        for n in [1usize, 2, 3, 7, 64, 65, 200] {
            let q_l: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 140 + i)).collect();
            let q_r: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 150 + i)).collect();
            let w = elements(n, 160);
            let rho = elements(1, 161)[0];
            let weigh = |q: &[Vec<Gf>]| -> Vec<Vec<Gf>> {
                q.iter().map(|row| row.iter().zip(&w).map(|(&x, &wc)| wc * x).collect()).collect()
            };
            let q_l_weighted = weigh(&q_l);
            for send_one in [false, true] {
                for portable in [false, true] {
                    let (plain, l, r) = run_fused::<PLAIN>(&q_l, &q_r, &rho, &w, send_one, portable);
                    let want_l = weigh(&l[..2]);
                    let (sums, wl, wr) = run_fused::<WEIGH>(&q_l, &q_r, &rho, &w, send_one, portable);
                    assert_eq!(sums, plain, "weigh n {n} send_one {send_one} portable {portable}");
                    assert_eq!((&wl[..2], &wr), (&want_l[..], &r), "weigh stores n {n}");
                    let (sums, wl, wr) = run_fused::<WEIGHTED>(&q_l_weighted, &q_r, &rho, &w, send_one, portable);
                    assert_eq!(sums, plain, "weighted n {n} send_one {send_one} portable {portable}");
                    assert_eq!((&wl[..2], &wr), (&want_l[..], &r), "weighted stores n {n}");
                }
            }
        }
    }

    #[test]
    fn scatter_and_contract_match_the_reference() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for seed in [70u64, 71, 72] {
            let mut idx = [0u8; 64];
            for e in idx.iter_mut() {
                *e = (next() >> 20) as u8;
            }
            let eq = elements(64, seed);
            let mut got = vec![Gf::zero(); 256];
            let mut want = got.clone();
            scatter_add(&mut got, &idx, &eq);
            generic::scatter_add(&mut want, &idx, &eq);
            assert_eq!(got, want, "scatter seed {seed}");
            // Four buckets at once, indices colliding within and across them.
            let idx4: [[u8; 64]; 4] = std::array::from_fn(|j| std::array::from_fn(|m| idx[(m + 7 * j) % 64] >> (j % 3)));
            let mut got4: Vec<Vec<Gf>> = (0..4).map(|j| elements(256, seed + 10 * j as u64)).collect();
            let mut want4 = got4.clone();
            let [a, b, c, d] = &mut got4[..] else { unreachable!() };
            scatter_add4([&mut a[..], &mut b[..], &mut c[..], &mut d[..]], &idx4, &eq);
            for (bucket, ix) in want4.iter_mut().zip(&idx4) {
                generic::scatter_add(bucket, ix, &eq);
            }
            assert_eq!(got4, want4, "scatter4 seed {seed}");
        }
        for entries in [2usize, 4, 16] {
            let t_e = elements(entries, 71);
            let t_o = elements(entries, 72);
            let bucket = elements(entries * entries, 73);
            assert_eq!(
                contract(&t_e, &t_o, &bucket),
                generic::contract(&t_e, &t_o, &bucket),
                "contract {entries}"
            );
        }
        for n in [0usize, 1, 2, 15, 16, 33] {
            let a = elements(n, 74);
            let b = elements(n, 75);
            assert_eq!(dot(&a, &b), generic::dot(&a, &b), "dot {n}");
            let want = a.iter().zip(&b).fold(Gf::zero(), |acc, (&x, &y)| acc + x * y);
            assert_eq!(dot(&a, &b), want, "dot vs field {n}");
        }
    }

    #[test]
    fn bucketed_first_round_matches_the_plain_slots() {
        let tabs: Vec<Vec<Gf>> = (0..4).map(|i| elements(256, 80 + i)).collect();
        let mut state = 0x0123_4567_89ab_cdefu64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for send_one in [false, true] {
            let mut want = Sums::zero();
            let mut bk = SumBuckets::new();
            bk.clear();
            let mut portable = generic::SumBuckets::new();
            portable.clear();
            for g in 0..5 {
                let mut pats = [[0u8; 64]; 4];
                for p in pats.iter_mut() {
                    for e in p.iter_mut() {
                        *e = (next() >> 23) as u8;
                    }
                }
                let eq = elements(64, 90 + g);
                let tab4: [&[Gf]; 4] = std::array::from_fn(|i| &tabs[i][..]);
                let tab_o = [&tabs[2][..], &tabs[3][..]];
                jit_sums_group(tab4, &pats, &eq, send_one, &mut want);
                jit_bucket_group(tab_o, &pats, &weights(&eq), send_one, &mut bk);
                generic::jit_bucket_group(tab_o, &pats, &portable_weights(&eq), send_one, &mut portable);
            }
            let tab_e = [&tabs[0][..], &tabs[1][..]];
            let want = want.finish();
            assert_eq!(jit_bucket_finish(tab_e, send_one, &bk), want, "send_one {send_one}");
            let got = generic::jit_bucket_finish(tab_e, send_one, &portable);
            assert_eq!(got, want, "portable send_one {send_one}");
        }
    }

    fn bucket_patterns(mode: usize, group: usize) -> [[u8; 64]; 4] {
        let mut state = 0x524f_554e_4442_5543u64 ^ group as u64;
        std::array::from_fn(|corner| {
            std::array::from_fn(|m| match mode {
                0 => 0,
                1 => 255,
                2 => ((m + corner) % 2 * 255) as u8,
                // All four SIMD lanes collide; successive groups revisit
                // the same bins with different weights and O values.
                3 => ((m / 4 + corner) % 4 * 85) as u8,
                _ => {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 23) as u8
                }
            })
        })
    }

    #[test]
    fn bucketed_round_matches_scalar_with_collisions_and_reuse() {
        let tables: Vec<Vec<Gf>> = (0..4).map(|i| elements(258, 710 + i)).collect();
        // Offset slices cover unaligned vector loads without changing the
        // 256-entry lookup domain. Inputs must remain untouched.
        let original = tables.clone();
        let tab: [&[Gf]; 4] = std::array::from_fn(|i| &tables[i][1..257]);
        let mut selected = SumBuckets::new();
        let mut generic = generic::SumBuckets::new();
        for send_one in [false, true] {
            for mode in 0..5 {
                for live in [0, 1, 31, 63, 64] {
                    for reuse in 0..2 {
                        selected.clear();
                        generic.clear();
                        let mut scalar = (Gf::zero(), Gf::zero());
                        for group in 0..3 {
                            let patterns = bucket_patterns(mode, group + 3 * reuse);
                            let mut weights = elements(66, 800 + (group + 3 * reuse) as u64);
                            weights[1 + live..65].fill(Gf::zero());
                            let eq = &weights[1..65];
                            jit_bucket_group(
                                [tab[2], tab[3]],
                                &patterns,
                                &self::weights(eq),
                                send_one,
                                &mut selected,
                            );
                            generic::jit_bucket_group(
                                [tab[2], tab[3]],
                                &patterns,
                                &portable_weights(eq),
                                send_one,
                                &mut generic,
                            );
                            for (m, &weight) in eq.iter().enumerate() {
                                let [l0, l1, r0, r1] =
                                    std::array::from_fn(|i| tab[i][patterns[i][m] as usize]);
                                let (le, re) = if send_one { (l1, r1) } else { (l0, r0) };
                                scalar.0 += weight * le * re;
                                scalar.1 += weight * (l0 + l1) * (r0 + r1);
                            }
                            let got = jit_bucket_finish([tab[0], tab[1]], send_one, &selected);
                            let want =
                                generic::jit_bucket_finish([tab[0], tab[1]], send_one, &generic);
                            let context = format!(
                                "send_one={send_one}, mode={mode}, live={live}, reuse={reuse}, group={group}"
                            );
                            assert_eq!(got, want, "generic: {context}");
                            assert_eq!(got, scalar, "scalar: {context}");
                        }
                    }
                }
            }
        }
        assert_eq!(tables, original);
    }

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    ))]
    #[test]
    #[ignore = "matched x86 JIT bucket microbenchmark; run explicitly on the benchmark host"]
    fn benchmark_jit_buckets_generic_vs_simd() {
        use std::{hint::black_box, time::Instant};

        let tables: Vec<Vec<Gf>> = (0..4).map(|i| elements(256, 910 + i)).collect();
        let tab: [&[Gf]; 4] = std::array::from_fn(|i| tables[i].as_slice());
        for groups in [1usize, 16, 256] {
            let iterations = 4096 / groups;
            for mode in [0, 3, 4] {
                let input: Vec<_> = (0..groups)
                    .map(|g| {
                        let eq = elements(64, 950 + g as u64);
                        (
                            bucket_patterns(mode, g),
                            weights(&eq),
                            portable_weights(&eq),
                        )
                    })
                    .collect();
                for send_one in [false, true] {
                    let mut selected = SumBuckets::new();
                    let mut generic = generic::SumBuckets::new();
                    let mut selected_row = || {
                        selected.clear();
                        for (patterns, eq, _) in &input {
                            jit_bucket_group(
                                [tab[2], tab[3]],
                                black_box(patterns),
                                black_box(eq),
                                send_one,
                                &mut selected,
                            );
                        }
                        black_box(jit_bucket_finish([tab[0], tab[1]], send_one, &selected))
                    };
                    let mut generic_row = || {
                        generic.clear();
                        for (patterns, _, eq) in &input {
                            generic::jit_bucket_group(
                                [tab[2], tab[3]],
                                black_box(patterns),
                                black_box(eq),
                                send_one,
                                &mut generic,
                            );
                        }
                        black_box(generic::jit_bucket_finish(
                            [tab[0], tab[1]],
                            send_one,
                            &generic,
                        ))
                    };
                    assert_eq!(selected_row(), generic_row());
                    let measure = |row: &mut dyn FnMut() -> (Gf, Gf)| {
                        let start = Instant::now();
                        for _ in 0..iterations {
                            black_box(row());
                        }
                        start.elapsed().as_secs_f64() * 1e9 / iterations as f64
                    };
                    let (mut scalar_ns, mut simd_ns) = (Vec::new(), Vec::new());
                    // Alternate order so each implementation runs first.
                    for sample in 0..5 {
                        if sample % 2 == 0 {
                            scalar_ns.push(measure(&mut generic_row));
                            simd_ns.push(measure(&mut selected_row));
                        } else {
                            simd_ns.push(measure(&mut selected_row));
                            scalar_ns.push(measure(&mut generic_row));
                        }
                    }
                    scalar_ns.sort_by(f64::total_cmp);
                    simd_ns.sort_by(f64::total_cmp);
                    eprintln!(
                        "jit_buckets groups={groups} mode={mode} send_one={send_one} scalar_ns={:.1} simd_ns={:.1} ratio={:.4}",
                        scalar_ns[2],
                        simd_ns[2],
                        simd_ns[2] / scalar_ns[2]
                    );
                }
            }
        }
    }

    #[test]
    fn nibble_finish_matches_the_full_one() {
        // E tables that are outer sums of nibble tables; O tables arbitrary.
        let additive = |seed: u64| -> Vec<Gf> {
            let (lo, hi) = (elements(16, seed), elements(16, seed + 1));
            (0..256).map(|a| lo[a & 15] + hi[a >> 4]).collect()
        };
        let tabs = [additive(190), additive(192), elements(256, 194), elements(256, 195)];
        let mut state = 0x0F1E_2D3C_4B5A_6978u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for send_one in [false, true] {
            let mut bk = SumBuckets::new();
            bk.clear();
            let mut portable = generic::SumBuckets::new();
            portable.clear();
            for g in 0..3 {
                let pats: [[u8; 64]; 4] =
                    std::array::from_fn(|_| std::array::from_fn(|_| (next() >> 29) as u8));
                let eq = elements(64, 196 + g);
                let tab_o = [&tabs[2][..], &tabs[3][..]];
                jit_bucket_group(tab_o, &pats, &weights(&eq), send_one, &mut bk);
                generic::jit_bucket_group(
                    tab_o,
                    &pats,
                    &portable_weights(&eq),
                    send_one,
                    &mut portable,
                );
            }
            let tab_e = [&tabs[0][..], &tabs[1][..]];
            let want = jit_bucket_finish(tab_e, send_one, &bk);
            assert_eq!(
                jit_bucket_finish_nibbles(tab_e, send_one, &bk),
                want,
                "send_one {send_one}"
            );
            let got = generic::jit_bucket_finish_nibbles(tab_e, send_one, &portable);
            assert_eq!(got, want, "portable send_one {send_one}");
        }
    }

    #[test]
    fn jit_groups_match_the_reference() {
        let tabs: Vec<Vec<Gf>> = (0..8).map(|i| elements(256, 50 + i)).collect();
        let mut pats = [[0u8; 64]; 8];
        let mut state = 0x1234_5678_9abc_def1u64;
        for p in pats.iter_mut() {
            for e in p.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *e = (state >> 17) as u8;
            }
        }
        let rho = elements(1, 60)[0];
        for n in [1usize, 2, 5, 63, 64] {
            let w = elements(64, 61);
            for send_one in [false, true] {
                let tab4 = [&tabs[0][..], &tabs[1][..], &tabs[2][..], &tabs[3][..]];
                let pat4 = [pats[0], pats[1], pats[2], pats[3]];
                let mut got = Sums::zero();
                jit_sums_group(tab4, &pat4, &w, send_one, &mut got);
                let mut want = generic::Sums::zero();
                generic::jit_sums_group(tab4, &pat4, &w, send_one, &mut want);
                assert_eq!(got.finish(), want.finish(), "sums n {n}");

                let tab8: [&[Gf]; 8] = std::array::from_fn(|i| &tabs[i][..]);
                let mut out = vec![vec![MaybeUninit::new(Gf::zero()); n]; 4];
                let mut want_out = out.clone();
                let mut got = Sums::zero();
                {
                    let (l, r) = out.split_at_mut(2);
                    let (l0, l1) = l.split_at_mut(1);
                    let (r0, r1) = r.split_at_mut(1);
                    jit_fold_group::<false, false>(
                        tab8, &pats, &rho, &weights(&w), send_one, [&mut l0[0], &mut l1[0]],
                        [&mut r0[0], &mut r1[0]], &mut got,
                    );
                }
                let mut want = generic::Sums::zero();
                {
                    let (l, r) = want_out.split_at_mut(2);
                    let (l0, l1) = l.split_at_mut(1);
                    let (r0, r1) = r.split_at_mut(1);
                    generic::jit_fold_group::<false, false>(
                        tab8, &pats, &rho, &portable_weights(&w), send_one,
                        [&mut l0[0], &mut l1[0]], [&mut r0[0], &mut r1[0]], &mut want,
                    );
                }
                assert_eq!(got.finish(), want.finish(), "fold n {n}");
                assert_eq!(init(&out), init(&want_out));
            }
            let mut got = vec![MaybeUninit::new(Gf::zero()); n];
            let mut want = vec![MaybeUninit::new(Gf::zero()); n];
            let tab2 = [&tabs[0][..], &tabs[1][..]];
            let pat2 = [pats[0], pats[1]];
            jit_product_group(tab2, &pat2, &mut got);
            generic::jit_product_group(tab2, &pat2, &mut want);
            assert_eq!(init(&[got]), init(&[want]), "product n {n}");
        }
    }

    #[test]
    fn pre_scaled_jit_fold_matches_the_original_fold() {
        let tabs: Vec<Vec<Gf>> = (0..8).map(|i| elements(256, 110 + i)).collect();
        let pats: [[u8; 64]; 8] =
            std::array::from_fn(|i| std::array::from_fn(|m| (53 * i + 17 * m) as u8));
        let w = elements(64, 120);
        for rho in [Gf::zero(), Gf::one(), elements(1, 121)[0]] {
            let scaled: Vec<Vec<Gf>> = tabs.iter().enumerate().map(|(i, table)| {
                let weight = if i & 2 == 0 { Gf::one() + rho } else { rho };
                table.iter().map(|&value| value * weight).collect()
            }).collect();
            let tab8: [&[Gf]; 8] = std::array::from_fn(|i| &tabs[i][..]);
            let scaled8: [&[Gf]; 8] = std::array::from_fn(|i| &scaled[i][..]);
            for n in [0usize, 1, 2, 3, 5, 31, 63, 64] {
                for send_one in [false, true] {
                    let mut want_out = vec![vec![MaybeUninit::new(Gf::zero()); n]; 4];
                    let mut want = generic::Sums::zero();
                    {
                        let (l, r) = want_out.split_at_mut(2);
                        let (l0, l1) = l.split_at_mut(1);
                        let (r0, r1) = r.split_at_mut(1);
                        generic::jit_fold_group::<false, false>(
                            tab8, &pats, &rho, &portable_weights(&w), send_one,
                            [&mut l0[0], &mut l1[0]], [&mut r0[0], &mut r1[0]], &mut want,
                        );
                    }
                    let want = want.finish();
                    for portable in [false, true] {
                        let mut out = vec![vec![MaybeUninit::new(Gf::zero()); n]; 4];
                        let (l, r) = out.split_at_mut(2);
                        let (l0, l1) = l.split_at_mut(1);
                        let (r0, r1) = r.split_at_mut(1);
                        let got = if portable {
                            let mut sums = generic::Sums::zero();
                            generic::jit_fold_group::<true, false>(
                                scaled8, &pats, &rho, &portable_weights(&w), send_one,
                                [&mut l0[0], &mut l1[0]], [&mut r0[0], &mut r1[0]], &mut sums,
                            );
                            sums.finish()
                        } else {
                            let mut sums = Sums::zero();
                            jit_fold_group::<true, false>(
                                scaled8, &pats, &rho, &weights(&w), send_one,
                                [&mut l0[0], &mut l1[0]], [&mut r0[0], &mut r1[0]], &mut sums,
                            );
                            sums.finish()
                        };
                        assert_eq!(got, want, "n {n} send_one {send_one} portable {portable}");
                        assert_eq!(init(&out), init(&want_out));
                    }
                }
            }
        }
    }

    /// One JIT fold group into fresh buffers: its sums and the four
    /// output quarters (`n` columns each).
    fn run_jit_fold<const PRE: bool, const WEIGH_L: bool>(
        tab: [&[Gf]; 8],
        pats: &[[u8; 64]; 8],
        rho: &Gf,
        w: &[Gf],
        send_one: bool,
        n: usize,
        portable: bool,
    ) -> ((Gf, Gf), Vec<Vec<Gf>>) {
        let mut out = vec![vec![MaybeUninit::new(Gf::zero()); n]; 4];
        let sums = {
            let (l, r) = out.split_at_mut(2);
            let (l0, l1) = l.split_at_mut(1);
            let (r0, r1) = r.split_at_mut(1);
            let (out_l, out_r) = ([&mut l0[0][..], &mut l1[0][..]], [&mut r0[0][..], &mut r1[0][..]]);
            if portable {
                let mut sums = generic::Sums::zero();
                let w = portable_weights(w);
                generic::jit_fold_group::<PRE, WEIGH_L>(
                    tab, pats, rho, &w, send_one, out_l, out_r, &mut sums,
                );
                sums.finish()
            } else {
                let mut sums = Sums::zero();
                let w = weights(w);
                jit_fold_group::<PRE, WEIGH_L>(
                    tab, pats, rho, &w, send_one, out_l, out_r, &mut sums,
                );
                sums.finish()
            }
        };
        (sums, init(&out))
    }

    #[test]
    fn factored_jit_fold_matches_scalar_expansion_with_tails_and_weights() {
        fn check<const PRE: bool, const WEIGH: bool>(
            compact: [&[Gf]; 8],
            expanded: [&[Gf]; 8],
            patterns: &[[u8; 64]; 8],
            rho: Gf,
            w: &[Gf],
            width: usize,
            send_one: bool,
        ) {
            let expected =
                run_jit_fold::<PRE, WEIGH>(expanded, patterns, &rho, w, send_one, width, true);
            let guard = Gf::from_polynomial_words([0xdead_beef, 0x1234_5678]);
            let mut out = vec![vec![MaybeUninit::new(guard); width + 2]; 4];
            let mut sums = Sums::zero();
            {
                let (l, r) = out.split_at_mut(2);
                let (l0, l1) = l.split_at_mut(1);
                let (r0, r1) = r.split_at_mut(1);
                jit_fold_factored_group::<PRE, WEIGH>(
                    compact,
                    patterns,
                    &rho,
                    &weights(w),
                    send_one,
                    [&mut l0[0][1..1 + width], &mut l1[0][1..1 + width]],
                    [&mut r0[0][1..1 + width], &mut r1[0][1..1 + width]],
                    &mut sums,
                );
            }
            assert_eq!(
                sums.finish(),
                expected.0,
                "width={width}, pre={PRE}, weigh={WEIGH}"
            );
            for (actual, expected) in init(&out).iter().zip(&expected.1) {
                assert_eq!(actual[0], guard);
                assert_eq!(actual[width + 1], guard);
                assert_eq!(&actual[1..1 + width], expected);
            }
        }
        let compact: [Vec<Gf>; 8] = std::array::from_fn(|corner| elements(32, 500 + corner as u64));
        let expanded: [Vec<Gf>; 8] = std::array::from_fn(|corner| {
            (0..256)
                .map(|pattern| compact[corner][pattern & 15] + compact[corner][16 + (pattern >> 4)])
                .collect()
        });
        let compact = std::array::from_fn(|corner| compact[corner].as_slice());
        let expanded = std::array::from_fn(|corner| expanded[corner].as_slice());
        let mut column_weights = elements(64, 550);
        column_weights[0] = Gf::zero();
        column_weights[1] = Gf::one();
        // The four full blocks cover every byte at every corner. Partial
        // widths also cover every SIMD/scalar tail without changing guards.
        for base in [0, 64, 128, 192] {
            let patterns = std::array::from_fn(|corner| {
                std::array::from_fn(|m| (base + m + 31 * corner) as u8)
            });
            for rho in [Gf::zero(), Gf::one(), elements(1, 551)[0]] {
                for width in [0, 1, 2, 3, 31, 63, 64] {
                    for send_one in [false, true] {
                        check::<false, false>(
                            compact,
                            expanded,
                            &patterns,
                            rho,
                            &column_weights,
                            width,
                            send_one,
                        );
                        check::<false, true>(
                            compact,
                            expanded,
                            &patterns,
                            rho,
                            &column_weights,
                            width,
                            send_one,
                        );
                        check::<true, false>(
                            compact,
                            expanded,
                            &patterns,
                            rho,
                            &column_weights,
                            width,
                            send_one,
                        );
                        check::<true, true>(
                            compact,
                            expanded,
                            &patterns,
                            rho,
                            &column_weights,
                            width,
                            send_one,
                        );
                    }
                }
            }
        }
    }

    /// The JIT fold that weighs its left half gives the plain fold's sums
    /// and stores `w·E'`, with and without pre-scaled tables.
    #[test]
    fn weighed_jit_fold_matches_the_plain_one() {
        let tabs: Vec<Vec<Gf>> = (0..8).map(|i| elements(256, 170 + i)).collect();
        let pats: [[u8; 64]; 8] = std::array::from_fn(|i| std::array::from_fn(|m| (29 * i + 71 * m + 5) as u8));
        let w = elements(64, 180);
        let rho = elements(1, 181)[0];
        let scaled: Vec<Vec<Gf>> = tabs
            .iter()
            .enumerate()
            .map(|(i, table)| {
                let weight = if i & 2 == 0 { Gf::one() + rho } else { rho };
                table.iter().map(|&value| value * weight).collect()
            })
            .collect();
        let tab8: [&[Gf]; 8] = std::array::from_fn(|i| &tabs[i][..]);
        let scaled8: [&[Gf]; 8] = std::array::from_fn(|i| &scaled[i][..]);
        for n in [0usize, 1, 2, 5, 31, 63, 64] {
            for send_one in [false, true] {
                for portable in [false, true] {
                    let (plain, out) = run_jit_fold::<false, false>(tab8, &pats, &rho, &w, send_one, n, portable);
                    let mut want = out.clone();
                    for m in 0..64 {
                        let c = col_of(m);
                        if c < n {
                            want[0][c] = w[m] * out[0][c];
                            want[1][c] = w[m] * out[1][c];
                        }
                    }
                    let got = run_jit_fold::<false, true>(tab8, &pats, &rho, &w, send_one, n, portable);
                    assert_eq!(got, (plain, want.clone()), "n {n} send_one {send_one} portable {portable}");
                    let got = run_jit_fold::<true, true>(scaled8, &pats, &rho, &w, send_one, n, portable);
                    assert_eq!(got, (plain, want), "pre-scaled n {n} send_one {send_one} portable {portable}");
                }
            }
        }
    }

    #[test]
    fn scale_in_place_matches_the_field_multiply() {
        for n in [0usize, 1, 2, 3, 7, 64, 65, 255, 256, 257] {
            let values = elements(n, 130);
            for scalar in [Gf::zero(), Gf::one(), elements(1, 131)[0]] {
                let want: Vec<Gf> = values.iter().map(|&value| value * scalar).collect();
                let mut got = values.clone();
                scale_in_place(&mut got, &scalar);
                assert_eq!(got, want, "n {n}");
                let mut portable = values.clone();
                generic::scale_in_place(&mut portable, &scalar);
                assert_eq!(portable, want, "portable n {n}");
            }
        }
    }

    #[test]
    fn nibble_tables_scale_like_every_entry() {
        for scalar in [Gf::zero(), Gf::one(), elements(1, 151)[0]] {
            // Three tables, each the outer sum of two random nibble tables.
            let mut values = Vec::new();
            for seed in [152u64, 154, 156] {
                let lo = elements(16, seed);
                let hi = elements(16, seed + 1);
                values.extend((0..256).map(|a| lo[a & 15] + hi[a >> 4]));
            }
            let mut want = values.clone();
            generic::scale_in_place(&mut want, &scalar);
            let mut got = values.clone();
            scale_nibble_tables(&mut got, &scalar);
            assert_eq!(got, want, "scalar {scalar:?}");
            let mut portable = values.clone();
            generic::scale_nibble_tables(&mut portable, &scalar);
            assert_eq!(portable, want, "portable scalar {scalar:?}");
        }
    }

    #[test]
    fn outer_sum_256_matches_the_definition() {
        for seed in [140u64, 141] {
            let lo: [Gf; 16] = elements(16, seed).try_into().expect("16 entries");
            let hi: [Gf; 16] = elements(16, seed + 10).try_into().expect("16 entries");
            let want: Vec<Gf> = (0..256).map(|a| lo[a & 15] + hi[a >> 4]).collect();
            let mut got = vec![MaybeUninit::new(Gf::zero()); 256];
            outer_sum_256(&lo, &hi, &mut got);
            assert_eq!(init(&[got])[0], want, "seed {seed}");
            let mut portable = vec![MaybeUninit::new(Gf::zero()); 256];
            generic::outer_sum_256(&lo, &hi, &mut portable);
            assert_eq!(init(&[portable])[0], want, "portable seed {seed}");
        }
    }

    #[test]
    fn fold_into_and_multiply_reversed_match_the_field() {
        for n in [0usize, 1, 2, 3, 7, 64, 65, 255] {
            let lo = elements(n, 190);
            let hi = elements(n, 191);
            for rho in [Gf::zero(), Gf::one(), elements(1, 192)[0]] {
                let want: Vec<Gf> = lo.iter().zip(&hi).map(|(&a, &b)| a + rho * (b - a)).collect();
                let mut got = lo.clone();
                fold_into(&mut got, &hi, &rho);
                assert_eq!(got, want, "fold n {n}");
                let mut portable = lo.clone();
                generic::fold_into(&mut portable, &hi, &rho);
                assert_eq!(portable, want, "portable fold n {n}");
            }
            let want: Vec<Gf> = (0..n).map(|i| lo[i] * hi[n - 1 - i]).collect();
            let mut got = lo.clone();
            multiply_reversed(&mut got, &hi);
            assert_eq!(got, want, "product n {n}");
            let mut portable = lo.clone();
            generic::multiply_reversed(&mut portable, &hi);
            assert_eq!(portable, want, "portable product n {n}");
        }
    }

    #[test]
    fn product_into_matches_the_field_multiply() {
        for n in [0usize, 1, 2, 3, 7, 64, 65, 200] {
            let a = elements(n, 101);
            let b = elements(n, 102);
            let mut got = vec![MaybeUninit::new(Gf::zero()); n];
            product_into(&a, &b, &mut got);
            let want: Vec<Gf> = a.iter().zip(&b).map(|(&x, &y)| x * y).collect();
            assert_eq!(init(&[got])[0], want, "n {n}");
        }
    }

    /// `xor3` (one EOR3 where the build has `sha3`) and its two-EOR path for
    /// targets without it both give the XOR of the words.
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_feature = "aes"
    ))]
    #[test]
    fn xor3_paths_match_the_word_xor() {
        use core::arch::aarch64::{vld1q_u64, vst1q_u64};

        let mut state = 0x0E03_5EED_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..64 {
            let words: [[u64; 2]; 3] = std::array::from_fn(|_| [next(), next()]);
            let want: [u64; 2] = std::array::from_fn(|k| words[0][k] ^ words[1][k] ^ words[2][k]);
            let (mut got, mut two_eors) = ([0u64; 2], [0u64; 2]);
            // SAFETY: NEON is enabled for the whole build, and each load and
            // store is of one `[u64; 2]`.
            unsafe {
                let [a, b, c] = words.map(|w| vld1q_u64(w.as_ptr()));
                vst1q_u64(got.as_mut_ptr(), neon::xor3(a, b, c));
                vst1q_u64(two_eors.as_mut_ptr(), neon::xor3_two_eors(a, b, c));
            }
            assert_eq!(got, want, "xor3 {i}");
            assert_eq!(two_eors, want, "two EORs {i}");
        }
    }

    #[test]
    fn dense_kernels_match_flat_reference_across_weight_layouts_and_tails() {
        for (columns, rows) in [(1, 1), (3, 1), (4096, 1), (4103, 1), (7, 3), (64, 5)] {
            let n = columns * rows;
            let eq_c = elements(columns, 201);
            let eq_y = elements(rows, 202);
            let weights: Vec<_> = (0..n)
                .map(|i| eq_c[i % columns] * eq_y[i / columns])
                .collect();
            for send_one in [false, true] {
                let mut left: Vec<_> = (0..4).map(|i| elements(n, 210 + i)).collect();
                let mut right: Vec<_> = (0..4).map(|i| elements(n, 220 + i)).collect();
                let expected = if send_one {
                    generic::round_sums_task::<true>(
                        &left[0], &left[1], &right[0], &right[1], &weights,
                    )
                } else {
                    generic::round_sums_task::<false>(
                        &left[0], &left[1], &right[0], &right[1], &weights,
                    )
                };
                let tensor = Weights {
                    eq_c: &eq_c,
                    eq_y: &eq_y,
                };
                assert_eq!(
                    round_sums(&left[0], &left[1], &right[0], &right[1], tensor, send_one),
                    expected
                );
                let original_l = left.clone();
                let original_r = right.clone();
                let mut expected_l = left.clone();
                let mut expected_r = right.clone();
                let rho = elements(1, 230)[0];
                let [a0, a1, a2, a3] = expected_l.as_mut_slice() else {
                    unreachable!()
                };
                let [b0, b1, b2, b3] = expected_r.as_mut_slice() else {
                    unreachable!()
                };
                let expected = if send_one {
                    generic::fused_task::<PLAIN, true>(
                        a0, a1, a2, a3, b0, b1, b2, b3, &rho, &weights,
                    )
                } else {
                    generic::fused_task::<PLAIN, false>(
                        a0, a1, a2, a3, b0, b1, b2, b3, &rho, &weights,
                    )
                };
                let [a0, a1, a2, a3] = left.as_mut_slice() else {
                    unreachable!()
                };
                let [b0, b1, b2, b3] = right.as_mut_slice() else {
                    unreachable!()
                };
                let actual = fused_fold_round(
                    a0,
                    a1,
                    a2,
                    a3,
                    b0,
                    b1,
                    b2,
                    b3,
                    rho,
                    tensor,
                    send_one,
                    Left::Plain,
                );
                assert_eq!(
                    actual, expected,
                    "columns={columns}, rows={rows}, send_one={send_one}"
                );
                assert_eq!(left, expected_l);
                assert_eq!(right, expected_r);

                // Only column weights persist in the left half. Row weights
                // belong to the sums, including for split tasks and tails.
                for mode in [Left::Weigh, Left::Weighted] {
                    let mut left = original_l.clone();
                    let mut right = original_r.clone();
                    if mode == Left::Weighted {
                        for row in &mut left {
                            for (i, value) in row.iter_mut().enumerate() {
                                *value *= eq_c[i % columns];
                            }
                        }
                    }
                    let mut wanted_left = expected_l.clone();
                    for (row_index, row) in wanted_left.iter_mut().enumerate() {
                        if row_index < 2 || mode == Left::Weighted {
                            for (i, value) in row.iter_mut().enumerate() {
                                *value *= eq_c[i % columns];
                            }
                        }
                    }
                    let [a0, a1, a2, a3] = left.as_mut_slice() else {
                        unreachable!()
                    };
                    let [b0, b1, b2, b3] = right.as_mut_slice() else {
                        unreachable!()
                    };
                    let actual = fused_fold_round(
                        a0, a1, a2, a3, b0, b1, b2, b3, rho, tensor, send_one, mode,
                    );
                    assert_eq!(
                        actual, expected,
                        "columns={columns}, rows={rows}, send_one={send_one}, mode={mode:?}"
                    );
                    assert_eq!(left, wanted_left);
                    assert_eq!(right, expected_r);
                }
            }
        }
    }

    #[test]
    fn selected_kernels_preserve_offset_slices_and_output_sentinels() {
        for n in 0..=17 {
            for offset in 0..4 {
                let a = elements(n + offset + 1, 301);
                let b = elements(n + offset + 1, 302);
                let range = offset..offset + n;
                let a = &a[range.clone()];
                let b = &b[range.clone()];
                let sentinel = elements(1, 303)[0];
                let mut output = vec![MaybeUninit::new(sentinel); offset + n + 1];
                product_into(a, b, &mut output[range.clone()]);
                let output = init(&[output]).pop().unwrap();
                assert!(output[..offset].iter().all(|&value| value == sentinel));
                assert_eq!(output[offset + n], sentinel);
                assert_eq!(
                    output[range],
                    a.iter().zip(b).map(|(&a, &b)| a * b).collect::<Vec<_>>()
                );
                assert_eq!(dot(a, b), generic::dot(a, b));
                assert_eq!(
                    round_sums_task::<false>(a, b, b, a, a),
                    generic::round_sums_task::<false>(a, b, b, a, a)
                );
                assert_eq!(
                    round_sums_task::<true>(a, b, b, a, a),
                    generic::round_sums_task::<true>(a, b, b, a, a)
                );
            }
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    ))]
    #[test]
    fn native_build_selects_four_lane_accumulators() {
        assert!(std::any::type_name::<Sums>().ends_with("kernels::x86::Sums"));
        assert_ne!(
            std::mem::size_of::<Sums>(),
            std::mem::size_of::<generic::Sums>()
        );
    }
}
