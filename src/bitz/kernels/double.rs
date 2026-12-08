//! Two dense rounds per pass over a table larger than the caches.
//!
//! A dense round sweeps its table once ([`super::fused_fold_round`]): it
//! folds the previous round's challenge in and accumulates its own two
//! sums. On a table of hundreds of megabytes that sweep is bound by memory
//! traffic, so the first in-tree rounds of a large layer are taken two at a
//! time: one pass ([`window_pass`]) folds the pending challenge and
//! accumulates the sums both rounds need (the [`Grid8`]), and the next pass
//! ([`fold2_round`]) folds both of the window's challenges at once, so the
//! table folded once in between is never written or read back. The
//! messages are the same field elements in the same order: a product of two
//! folded values is a quadratic in the challenge whose coefficients are
//! node sums, and folding with two challenges at once is the composition
//! of the two folds. Only the first eligible pass of a layer takes two
//! rounds, only over a table larger than the caches and only in a pool of
//! four threads or more ([`opens`]).
//!
//! Both passes read two or four input blocks per output block, a power of
//! two apart and so competing for the same cache sets. A task therefore
//! works in runs of [`RUN`] columns: it folds one output run at a time from
//! its input runs, and only then reads the folded runs back, from the
//! first-level cache, for the sums.

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use super::{Gf, Left, Weights, total};
use crate::cfg_into_iter;

#[cfg(not(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_feature = "aes"
)))]
use self::generic as backend;
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_feature = "aes"
))]
use self::neon as backend;

/// The columns a task folds before it reads them back for the sums: eight
/// runs of 4 KiB, well inside the first-level cache of either kind of core.
/// Not swept; a wrong value costs speed only.
const RUN: usize = 1 << 8;

/// A window opens over halves of at least `2^MIN_HALF_LOG` entries (16 MiB
/// each), counted before the pending fold: the pass it saves is bound by
/// memory traffic only on tables larger than the caches. On the reference
/// shapes the dense tails and level 4 have halves of `2^(n−5)` entries
/// (level `ℓ ≥ 5`: `2^(n−ℓ−1)`), so the windows start at `n = 25`. Measured
/// on an Apple M5 Pro (6 performance and 12 slower cores), prove on 6 and
/// 18 threads: `2^19`, which opens windows at `n = 24` too, gains nothing
/// there (9.44 and 9.40 ms against 9.39 and 9.37), and `2^21`, which leaves
/// `n = 25` without them, takes 3.1 and 7.5 % longer there. A wrong value
/// costs speed only.
const MIN_HALF_LOG: usize = 20;

/// The windows of a layer: its first eligible pass only. A second window
/// right after the first gains nothing: with two, prove at `n = 28` took
/// 100.6 ms against 99.9 on 6 threads and 65.8 against 66.4 on 18 (same
/// machine; at `n = 26` the pass after the first window is too small for
/// another). With one, a window never opens right after another, so the
/// window pass that folds the previous window's two challenges first
/// (`Pending::Two` in [`window_pass`]) runs only in the tests. A wrong
/// value costs speed only.
const WINDOWS: usize = 1;

/// Windows open only in pools of at least `MIN_THREADS` threads. On one to
/// three threads a pass is bound more by its arithmetic than by memory
/// traffic, and next to the fused round (three-limb sums, the left half
/// weighed from the layer's first round) a window's node sums cost more
/// than the sweep it saves: with windows, prove took 1.1 to 3.3 % longer at
/// `n = 26..30` on one and two threads, and on three 1.8 to 3.3 % longer at
/// `n = 27, 28` and 4.5 and 6.9 % at `n = 29, 30` (alike at `n = 25, 26`).
/// At four to six threads it depends on the size (2.7 to 5.9 % less at
/// `n = 26`; on four threads up to 1.7 % more at `n = 27..29`, on six from
/// `n = 29`), and the loss follows `n` rather than the size of the pass:
/// at `n = 28` on four threads passes of `2^20` and `2^21` entries lose
/// too. At 12 and 18 threads the windows take 1.4 to 4.1 % off the prove.
/// Measured on an Apple M5 Pro (6 performance and 12 slower cores). A
/// wrong value costs speed only.
const MIN_THREADS: usize = 4;

/// A test's choice of the passes that take two rounds, whatever the size
/// and the thread count: none, the first eligible one of a layer, or every
/// eligible one.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forced {
    Never,
    Once,
    Always,
}

#[cfg(test)]
thread_local! {
    /// A test's override of [`opens`] on its own thread.
    pub(crate) static FORCED: std::cell::Cell<Option<Forced>> = const { std::cell::Cell::new(None) };
}

/// Whether an eligible pass over halves of `entries` entries, in a layer
/// that has had `opened` windows, takes two rounds in the current pool.
pub(crate) fn opens(entries: usize, opened: usize) -> bool {
    #[cfg(test)]
    if let Some(forced) = FORCED.get() {
        return match forced {
            Forced::Never => false,
            Forced::Once => opened == 0,
            Forced::Always => true,
        };
    }
    #[cfg(feature = "parallel")]
    let threads = rayon::current_num_threads();
    #[cfg(not(feature = "parallel"))]
    let threads = 1;
    opened < WINDOWS && entries >= 1usize << MIN_HALF_LOG && threads >= MIN_THREADS
}

/// The challenges a window pass folds into its table first: the previous
/// round's, or the two of the window before it (`Two(ρa, ρb)`, `ρa` drawn
/// first, on the higher index bit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pending {
    One(Gf),
    Two(Gf, Gf),
}

impl Pending {
    /// How many index bits the table still carries unfolded.
    fn bits(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Two(..) => 2,
        }
    }

    /// The fold multipliers `(ρa, ρb, ρa·ρb)`, zero where there is none.
    fn multipliers(&self) -> [Gf; 3] {
        match *self {
            Self::One(rho) => [rho, Gf::zero(), Gf::zero()],
            Self::Two(ra, rb) => [ra, rb, ra * rb],
        }
    }
}

/// The node sums `S(a, b) = Σ w·L(a, b)·R(a, b)` of two consecutive rounds,
/// `a` the first round's node and `b` the second's, over `{0, 1, ∞}²`
/// without `(1, 1)` — `∞` the difference of the two corners — in the order
/// `00, 01, 10, ∞0, ∞1, 0∞, 1∞, ∞∞`. These eight give both rounds' messages
/// when neither sends its value at one (the claim fixes the ninth).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Grid8(pub(crate) [Gf; 8]);

impl Grid8 {
    fn zero() -> Self {
        Self([Gf::zero(); 8])
    }

    fn add(self, other: Self) -> Self {
        Self(std::array::from_fn(|k| self.0[k] + other.0[k]))
    }

    fn scale(self, w: Gf) -> Self {
        Self(self.0.map(|x| x * w))
    }

    /// The first round's `(Σ_0, Σ_∞)`. Its eq weight is the window's times
    /// `eq(z′, v)` on the second round's bit `v` (`z′` that round's
    /// coordinate), so each is `(1 − z′)·S(·, 0) + z′·S(·, 1)`.
    pub(crate) fn this_round(&self, z_next: Gf) -> (Gf, Gf) {
        let [s00, s01, _, si0, si1, ..] = self.0;
        let a = Gf::one() - z_next;
        (a * s00 + z_next * s01, a * si0 + z_next * si1)
    }

    /// The second round's `(Σ_0, Σ_∞)` once the first is bound to `r`: a
    /// product of two values folded with `r` is
    /// `L0·R0 + r·(L1·R1 − L0·R0 − L∞·R∞) + r²·L∞·R∞`, at the second node
    /// `0` and, the node map being linear, at `∞`.
    pub(crate) fn next_round(&self, r: Gf) -> (Gf, Gf) {
        let [s00, _, s10, si0, _, s0i, s1i, sii] = self.0;
        let r2 = r * r;
        (
            s00 + r * (s10 + s00 + si0) + r2 * si0,
            s0i + r * (s1i + s0i + sii) + r2 * sii,
        )
    }
}

/// One half of a pass's table cut into blocks of `block` entries, for tasks
/// that each own the same index range of every block.
#[derive(Clone, Copy)]
struct Blocks<'a> {
    ptr: *mut Gf,
    len: usize,
    block: usize,
    half: std::marker::PhantomData<&'a mut [Gf]>,
}

// SAFETY: the pointer is only dereferenced through `Blocks::run`, whose
// callers keep the runs they hold disjoint across threads.
unsafe impl Send for Blocks<'_> {}
unsafe impl Sync for Blocks<'_> {}

impl<'a> Blocks<'a> {
    fn new(half: &'a mut [Gf], block: usize) -> Self {
        Self {
            ptr: half.as_mut_ptr(),
            len: half.len(),
            block,
            half: std::marker::PhantomData,
        }
    }

    /// Entries `at..at + n` of block `b`.
    ///
    /// # Safety
    /// No other live reference to those entries may exist while this one
    /// does.
    #[inline]
    unsafe fn run(&self, b: usize, at: usize, n: usize) -> &'a mut [Gf] {
        assert!(at + n <= self.block && (b + 1) * self.block <= self.len);
        // SAFETY: in bounds by the assertion; exclusivity is the caller's.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(b * self.block + at), n) }
    }
}

/// Two dense rounds in one pass. Each half holds `4·2^p` blocks of
/// `rows·width` entries, `p` the number of pending challenges: block
/// `(pending bits, u, v)` with `u` the first round's bit and `v` the
/// second's. The pass folds the pending challenges into the blocks
/// `(0…0, u, v)` in place — output `(u, v, x″)` overwrites input
/// `(0…0, u, v, x″)`, which only it reads — and accumulates the window's
/// [`Grid8`] over the folded corners, with weight `eq_y[y″]·eq_c[c]` at
/// `x″ = (y″, c)`. The left half carries the column weights `eq_c` on the
/// way out: it arrives with them ([`Left::Weighted`]), or the pass
/// multiplies its folded values by them ([`Left::Weigh`]).
pub(crate) fn window_pass(
    l: &mut [Gf],
    r: &mut [Gf],
    pending: Pending,
    w: Weights<'_>,
    left: Left,
) -> Grid8 {
    assert!(
        left != Left::Plain,
        "a window's left half carries the column weights"
    );
    let (width, rows) = (w.width(), w.rows());
    let x = width * rows;
    let blocks = 4usize << pending.bits();
    assert!(
        l.len() == blocks * x && r.len() == blocks * x,
        "a window reads 4·2^pending blocks per half"
    );
    let rho = pending.multipliers();
    let weigh = left == Left::Weigh;
    let (lh, rh) = (Blocks::new(l, x), Blocks::new(r, x));
    let partials: Vec<Grid8> = cfg_into_iter!(0..rows, 1)
        .map(|y| {
            // SAFETY: task `y` owns entries `y·width..(y + 1)·width` of
            // every block: the tasks partition each block into its rows,
            // and the blocks do not overlap.
            let grid = unsafe { window_task(lh, rh, y * width, pending, &rho, weigh, w.eq_c) };
            grid.scale(w.eq_y[y])
        })
        .collect();
    partials.into_iter().fold(Grid8::zero(), Grid8::add)
}

/// One row of [`window_pass`]: entries `at..at + ec.len()` of every block,
/// `ec` their columns' weights, which the folded left values take when
/// `weigh`.
///
/// # Safety
/// No other task may touch those entries while this one runs.
unsafe fn window_task(
    l: Blocks<'_>,
    r: Blocks<'_>,
    at: usize,
    pending: Pending,
    rho: &[Gf; 3],
    weigh: bool,
    ec: &[Gf],
) -> Grid8 {
    let mut grid = Grid8::zero();
    let mut done = 0usize;
    while done < ec.len() {
        let n = RUN.min(ec.len() - done);
        let (at, wc) = (at + done, &ec[done..done + n]);
        // SAFETY: each run below is of a distinct block, or of a block
        // whose earlier reference is dead, inside this task's entries.
        unsafe {
            for (half, weights) in [(l, weigh.then_some(wc)), (r, None)] {
                for uv in 0..4 {
                    let out = half.run(uv, at, n);
                    match pending {
                        Pending::One(_) => {
                            fold1_run(out, half.run(4 + uv, at, n), &rho[0], weights)
                        }
                        Pending::Two(..) => fold2_run(
                            out,
                            [
                                &*half.run(4 + uv, at, n),
                                &*half.run(8 + uv, at, n),
                                &*half.run(12 + uv, at, n),
                            ],
                            rho,
                            weights,
                        ),
                    }
                }
            }
            let lq: [&[Gf]; 4] = std::array::from_fn(|uv| &*l.run(uv, at, n));
            let rq: [&[Gf]; 4] = std::array::from_fn(|uv| &*r.run(uv, at, n));
            grid = grid.add(Grid8(backend::grid_run(lq, rq)));
        }
        done += n;
    }
    grid
}

/// One dense round over a table with the two challenges of a window
/// pending and the column weights in its left half: each half holds the
/// eight blocks `(a, b, u)` of `rows·width` entries, `a` and `b` the bits
/// bound by `ra` and `rb` and `u` this round's. The pass folds both
/// challenges into the blocks `(0, 0, u)` in place and accumulates the
/// round sums over the folded pairs, as [`super::fused_fold_round`] does
/// with one challenge and [`Left::Weighted`].
pub(crate) fn fold2_round(
    l: &mut [Gf],
    r: &mut [Gf],
    ra: Gf,
    rb: Gf,
    w: Weights<'_>,
    send_one: bool,
) -> (Gf, Gf) {
    let h = w.width() * w.rows();
    assert!(
        l.len() == 8 * h && r.len() == 8 * h,
        "two pending folds leave eight blocks per half"
    );
    let rho = Pending::Two(ra, rb).multipliers();
    let task = w.task_len();
    let (lh, rh) = (Blocks::new(l, h), Blocks::new(r, h));
    let partials: Vec<(Gf, Gf)> = cfg_into_iter!(0..h.div_ceil(task), 1)
        .map(|i| {
            let (y, _) = w.task_pos(i);
            let start = i * task;
            // SAFETY: task `i` owns entries `i·task..(i + 1)·task` of every
            // block: the tasks partition each block, and the blocks do not
            // overlap.
            let (e, f) = unsafe { fold2_task(lh, rh, start, task.min(h - start), &rho, send_one) };
            let wy = w.eq_y[y];
            (e * wy, f * wy)
        })
        .collect();
    total(partials)
}

/// One task of [`fold2_round`]: entries `at..at + len` of every block.
///
/// # Safety
/// No other task may touch those entries while this one runs.
unsafe fn fold2_task(
    l: Blocks<'_>,
    r: Blocks<'_>,
    at: usize,
    len: usize,
    rho: &[Gf; 3],
    send_one: bool,
) -> (Gf, Gf) {
    let mut sums = (Gf::zero(), Gf::zero());
    let mut done = 0usize;
    while done < len {
        let n = RUN.min(len - done);
        let at = at + done;
        // SAFETY: as in `window_task`.
        let (e, f) = unsafe {
            for half in [l, r] {
                for u in 0..2 {
                    fold2_run(
                        half.run(u, at, n),
                        [
                            &*half.run(2 + u, at, n),
                            &*half.run(4 + u, at, n),
                            &*half.run(6 + u, at, n),
                        ],
                        rho,
                        None,
                    );
                }
            }
            backend::weighted_sums_run(
                l.run(0, at, n),
                l.run(1, at, n),
                r.run(0, at, n),
                r.run(1, at, n),
                send_one,
            )
        };
        sums = (sums.0 + e, sums.1 + f);
        done += n;
    }
    sums
}

/// `v0[i] + ρ·(v1[i] − v0[i])` into `v0`, times `weigh[i]` when given.
fn fold1_run(v0: &mut [Gf], v1: &[Gf], rho: &Gf, weigh: Option<&[Gf]>) {
    match weigh {
        Some(w) => backend::fold1_run::<true>(v0, v1, rho, w),
        None => backend::fold1_run::<false>(v0, v1, rho, &[]),
    }
}

/// The two pending folds at once into `v00`: with `v = [v01, v10, v11]`
/// (`a` the higher bit, folded with `rho[0] = ρa`; `b` with `rho[1] = ρb`;
/// `rho[2] = ρa·ρb`), `v00 + ρa·(v10 − v00) + ρb·(v01 − v00) +
/// ρa·ρb·(v11 − v10 − v01 + v00)` — the value of the two single folds —
/// times `weigh[i]` when given.
fn fold2_run(v00: &mut [Gf], v: [&[Gf]; 3], rho: &[Gf; 3], weigh: Option<&[Gf]>) {
    match weigh {
        Some(w) => backend::fold2_run::<true>(v00, v, rho, w),
        None => backend::fold2_run::<false>(v00, v, rho, &[]),
    }
}

/// The portable kernels, and the reference the NEON ones are tested
/// against.
#[cfg_attr(
    all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_feature = "aes"
    ),
    allow(dead_code)
)]
pub(crate) mod generic {
    use super::super::generic::fold;
    use super::Gf;
    use crate::utils::wide_mul::WideMulAcc;

    type Wide = <Gf as WideMulAcc>::Wide;

    pub(crate) fn fold1_run<const WEIGH: bool>(v0: &mut [Gf], v1: &[Gf], rho: &Gf, w: &[Gf]) {
        for i in 0..v0.len() {
            let f = fold(*rho, v0[i], v1[i]);
            v0[i] = if WEIGH { w[i] * f } else { f };
        }
    }

    /// The two single folds, the older challenge first.
    pub(crate) fn fold2_run<const WEIGH: bool>(
        v00: &mut [Gf],
        v: [&[Gf]; 3],
        rho: &[Gf; 3],
        w: &[Gf],
    ) {
        let [v01, v10, v11] = v;
        for i in 0..v00.len() {
            let f = fold(
                rho[1],
                fold(rho[0], v00[i], v10[i]),
                fold(rho[0], v01[i], v11[i]),
            );
            v00[i] = if WEIGH { w[i] * f } else { f };
        }
    }

    /// The nodes `00, 01, 10, ∞0, ∞1, 0∞, 1∞, ∞∞` of the corners
    /// `c[2u + v]`.
    pub(crate) fn nodes(c: [Gf; 4]) -> [Gf; 8] {
        let (i0, i1) = (c[2] - c[0], c[3] - c[1]);
        [c[0], c[1], c[2], i0, i1, c[1] - c[0], c[3] - c[2], i1 - i0]
    }

    /// The node sums of a run over the corners `l[2u + v]`, `r[2u + v]` of
    /// each column, the left ones carrying the column weights.
    pub(crate) fn grid_run(l: [&[Gf]; 4], r: [&[Gf]; 4]) -> [Gf; 8] {
        let zero = Gf::zero();
        let mut acc: [Wide; 8] = std::array::from_fn(|_| <Gf as WideMulAcc>::wide_zero(&zero));
        for c in 0..l[0].len() {
            let ln = nodes(std::array::from_fn(|k| l[k][c]));
            let rn = nodes(std::array::from_fn(|k| r[k][c]));
            for k in 0..8 {
                <Gf as WideMulAcc>::wide_add_assign(
                    &mut acc[k],
                    &<Gf as WideMulAcc>::mul_wide(&ln[k], &rn[k]),
                );
            }
        }
        acc.map(<Gf as WideMulAcc>::from_wide)
    }

    /// `Σ l_end·r_end` and `Σ (l1 − l0)·(r1 − r0)` over a run whose left
    /// pair carries the weights, `l_end = l1` when `send_one`.
    pub(crate) fn weighted_sums_run(
        l0: &[Gf],
        l1: &[Gf],
        r0: &[Gf],
        r1: &[Gf],
        send_one: bool,
    ) -> (Gf, Gf) {
        let zero = Gf::zero();
        let mut end = <Gf as WideMulAcc>::wide_zero(&zero);
        let mut inf = <Gf as WideMulAcc>::wide_zero(&zero);
        for c in 0..l0.len() {
            let (le, re) = if send_one { (l1[c], r1[c]) } else { (l0[c], r0[c]) };
            <Gf as WideMulAcc>::wide_add_assign(&mut end, &<Gf as WideMulAcc>::mul_wide(&le, &re));
            <Gf as WideMulAcc>::wide_add_assign(
                &mut inf,
                &<Gf as WideMulAcc>::mul_wide(&(l1[c] - l0[c]), &(r1[c] - r0[c])),
            );
        }
        (
            <Gf as WideMulAcc>::from_wide(end),
            <Gf as WideMulAcc>::from_wide(inf),
        )
    }
}

/// The aarch64 kernels: register-resident 256-bit accumulators reduced once
/// per run, the pass-fixed fold multipliers preprocessed.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_feature = "aes"
))]
pub(crate) mod neon {
    use core::arch::aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64};

    use field::gf128::neon::{clmul_256, fold_x64, ld, mul_fixed_wide, prep_fixed};

    use super::super::neon::{Acc, acc_add, acc_zero, fold1, mul_red, st, to_elt};
    use super::Gf;

    pub(crate) fn fold1_run<const WEIGH: bool>(v0: &mut [Gf], v1: &[Gf], rho: &Gf, w: &[Gf]) {
        let n = v0.len();
        assert!(v1.len() >= n && (!WEIGH || w.len() >= n));
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, bounded
        // by the assertion; each entry is loaded before it is stored.
        unsafe {
            let (rl, rh) = prep_fixed(rho);
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            macro_rules! entry {
                ($i:expr) => {{
                    let i = $i;
                    let mut f = fold1(
                        rl,
                        rh,
                        g,
                        z,
                        ld(v0.get_unchecked(i)),
                        ld(v1.get_unchecked(i)),
                    );
                    if WEIGH {
                        f = mul_red(ld(w.get_unchecked(i)), f, g, z);
                    }
                    st(v0.get_unchecked_mut(i), f);
                }};
            }
            let mut i = 0usize;
            while i + 2 <= n {
                entry!(i);
                entry!(i + 1);
                i += 2;
            }
            if i < n {
                entry!(i);
            }
        }
    }

    /// The arity-4 fold with `(ρa, ρb, ρa·ρb)` preprocessed: three
    /// unreduced products XOR-combined and reduced once (13 PMULLs where
    /// the three single folds take 15). Reduction is `F₂`-linear, so this
    /// is the same field element as the single folds.
    #[inline(always)]
    unsafe fn fold2(
        p: &[(uint64x2_t, uint64x2_t); 3],
        g: uint64x2_t,
        z: uint64x2_t,
        v00: uint64x2_t,
        v01: uint64x2_t,
        v10: uint64x2_t,
        v11: uint64x2_t,
    ) -> uint64x2_t {
        // SAFETY: as `neon::pmull_lo`.
        unsafe {
            let d1 = veorq_u64(v10, v00);
            let d2 = veorq_u64(v01, v00);
            let d3 = veorq_u64(d1, veorq_u64(v11, v01));
            let (mut tl, mut tm) = mul_fixed_wide(d1, p[0].0, p[0].1);
            let (l2, m2) = mul_fixed_wide(d2, p[1].0, p[1].1);
            let (l3, m3) = mul_fixed_wide(d3, p[2].0, p[2].1);
            tl = veorq_u64(tl, veorq_u64(l2, l3));
            tm = veorq_u64(tm, veorq_u64(m2, m3));
            veorq_u64(v00, fold_x64(tl, tm, g, z))
        }
    }

    pub(crate) fn fold2_run<const WEIGH: bool>(
        v00: &mut [Gf],
        v: [&[Gf]; 3],
        rho: &[Gf; 3],
        w: &[Gf],
    ) {
        let n = v00.len();
        let [v01, v10, v11] = v;
        assert!(v01.len() >= n && v10.len() >= n && v11.len() >= n && (!WEIGH || w.len() >= n));
        // SAFETY: as `fold1_run`.
        unsafe {
            let p = [prep_fixed(&rho[0]), prep_fixed(&rho[1]), prep_fixed(&rho[2])];
            let g = vdupq_n_u64(0x87);
            let z = vdupq_n_u64(0);
            macro_rules! entry {
                ($i:expr) => {{
                    let i = $i;
                    let mut f = fold2(
                        &p,
                        g,
                        z,
                        ld(v00.get_unchecked(i)),
                        ld(v01.get_unchecked(i)),
                        ld(v10.get_unchecked(i)),
                        ld(v11.get_unchecked(i)),
                    );
                    if WEIGH {
                        f = mul_red(ld(w.get_unchecked(i)), f, g, z);
                    }
                    st(v00.get_unchecked_mut(i), f);
                }};
            }
            let mut i = 0usize;
            while i + 2 <= n {
                entry!(i);
                entry!(i + 1);
                i += 2;
            }
            if i < n {
                entry!(i);
            }
        }
    }

    pub(crate) fn grid_run(l: [&[Gf]; 4], r: [&[Gf]; 4]) -> [Gf; 8] {
        let n = l[0].len();
        assert!(l.iter().chain(&r).all(|q| q.len() == n));
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, bounded
        // by the assertion.
        unsafe {
            let mut acc: [Acc; 8] = [acc_zero(); 8];
            for c in 0..n {
                let lc: [uint64x2_t; 4] = std::array::from_fn(|k| ld(l[k].get_unchecked(c)));
                let rc: [uint64x2_t; 4] = std::array::from_fn(|k| ld(r[k].get_unchecked(c)));
                let (li0, li1) = (veorq_u64(lc[2], lc[0]), veorq_u64(lc[3], lc[1]));
                let (ri0, ri1) = (veorq_u64(rc[2], rc[0]), veorq_u64(rc[3], rc[1]));
                acc_add(&mut acc[0], clmul_256(lc[0], rc[0]));
                acc_add(&mut acc[1], clmul_256(lc[1], rc[1]));
                acc_add(&mut acc[2], clmul_256(lc[2], rc[2]));
                acc_add(&mut acc[3], clmul_256(li0, ri0));
                acc_add(&mut acc[4], clmul_256(li1, ri1));
                acc_add(
                    &mut acc[5],
                    clmul_256(veorq_u64(lc[1], lc[0]), veorq_u64(rc[1], rc[0])),
                );
                acc_add(
                    &mut acc[6],
                    clmul_256(veorq_u64(lc[3], lc[2]), veorq_u64(rc[3], rc[2])),
                );
                acc_add(&mut acc[7], clmul_256(veorq_u64(li0, li1), veorq_u64(ri0, ri1)));
            }
            acc.map(|a| to_elt(a))
        }
    }

    pub(crate) fn weighted_sums_run(
        l0: &[Gf],
        l1: &[Gf],
        r0: &[Gf],
        r1: &[Gf],
        send_one: bool,
    ) -> (Gf, Gf) {
        let n = l0.len();
        assert!(l1.len() >= n && r0.len() >= n && r1.len() >= n);
        // SAFETY: as `neon::pmull_lo`; every index is below `n`, bounded
        // by the assertion.
        unsafe {
            let (mut ea, mut ia) = (acc_zero(), acc_zero());
            let (mut eb, mut ib) = (acc_zero(), acc_zero());
            macro_rules! column {
                ($c:expr, $end:expr, $inf:expr) => {{
                    let c = $c;
                    let (a0, a1) = (ld(l0.get_unchecked(c)), ld(l1.get_unchecked(c)));
                    let (b0, b1) = (ld(r0.get_unchecked(c)), ld(r1.get_unchecked(c)));
                    let (le, re) = if send_one { (a1, b1) } else { (a0, b0) };
                    acc_add($end, clmul_256(le, re));
                    acc_add($inf, clmul_256(veorq_u64(a1, a0), veorq_u64(b1, b0)));
                }};
            }
            let mut c = 0usize;
            while c + 2 <= n {
                column!(c, &mut ea, &mut ia);
                column!(c + 1, &mut eb, &mut ib);
                c += 2;
            }
            if c < n {
                column!(c, &mut ea, &mut ia);
            }
            acc_add(&mut ea, eb);
            acc_add(&mut ia, ib);
            (to_elt(ea), to_elt(ia))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::super::{fused_fold_round, generic::fold, round_sums, tests::elements};
    use super::*;
    use crate::bitz::build_kernel_prover;
    use crate::bitz::forest::{Forest, PatternMode};
    use crate::bitz::gkr::{Point, Weighing, eq_table, prove_dense_rounds, weighable};

    /// The first half of `t` folded with its second.
    fn halve(t: &[Gf], rho: Gf) -> Vec<Gf> {
        let half = t.len() / 2;
        (0..half).map(|i| fold(rho, t[i], t[i + half])).collect()
    }

    /// `eq_c[c]·t[i]` at every entry, `c` the entry's column.
    fn weigh(t: &[Gf], eq_c: &[Gf]) -> Vec<Gf> {
        t.iter()
            .enumerate()
            .map(|(i, &v)| eq_c[i % eq_c.len()] * v)
            .collect()
    }

    /// The node sums over a table of four blocks `(u, v)` of `rows·width`
    /// entries, with weights `eq_y[y]·eq_c[c]`, by the field's operators.
    fn grid_ref(l: &[Gf], r: &[Gf], eq_c: &[Gf], eq_y: &[Gf]) -> [Gf; 8] {
        let (width, x) = (eq_c.len(), eq_c.len() * eq_y.len());
        let mut want = [Gf::zero(); 8];
        for i in 0..x {
            let corners = |t: &[Gf]| -> [Gf; 4] { std::array::from_fn(|uv| t[uv * x + i]) };
            let (ln, rn) = (generic::nodes(corners(l)), generic::nodes(corners(r)));
            let weight = eq_y[i / width] * eq_c[i % width];
            for k in 0..8 {
                want[k] = want[k] + weight * ln[k] * rn[k];
            }
        }
        want
    }

    /// The grid gives the rounds the single passes give: round `j`'s sums
    /// over the table, whose row weights carry `eq(z′, v)` on their top
    /// bit, then round `j + 1`'s over the table folded with `r_j`.
    #[test]
    fn grid_gives_both_rounds() {
        let one = Gf::one();
        for (width, rows) in [(1usize, 1usize), (4, 1), (8, 2), (64, 4), (300, 3)] {
            let x = width * rows;
            let (l, r) = (elements(4 * x, 300), elements(4 * x, 301));
            let (eq_c, eq_y2) = (elements(width, 302), elements(rows, 303));
            let (z_next, rj) = (elements(1, 304)[0], elements(1, 305)[0]);
            let eq_y: Vec<Gf> = (0..2 * rows)
                .map(|y| (if y < rows { one - z_next } else { z_next }) * eq_y2[y % rows])
                .collect();
            let single = Weights {
                eq_c: &eq_c,
                eq_y: &eq_y,
            };
            let first = round_sums(
                &l[..2 * x],
                &l[2 * x..],
                &r[..2 * x],
                &r[2 * x..],
                single,
                false,
            );
            let (fl, fr) = (halve(&l, rj), halve(&r, rj));
            let w = Weights {
                eq_c: &eq_c,
                eq_y: &eq_y2,
            };
            let second = round_sums(&fl[..x], &fl[x..], &fr[..x], &fr[x..], w, false);
            let grid = Grid8(grid_ref(&l, &r, &eq_c, &eq_y2));
            let label = format!("width {width} rows {rows}");
            assert_eq!(grid.this_round(z_next), first, "round j {label}");
            assert_eq!(grid.next_round(rj), second, "round j + 1 {label}");
        }
    }

    /// A window pass folds its pending challenges into the prefix and sums
    /// the grid exactly as the single folds and the node sums over the
    /// folded table do: one or two challenges, a weighing or weighted left
    /// half, rows shorter and longer than a run.
    #[test]
    fn window_pass_matches_the_folds() {
        for (width, rows) in [
            (1usize, 1usize),
            (2, 2),
            (8, 1),
            (64, 4),
            (128, 2),
            (1024, 1),
            (700, 2),
        ] {
            let x = width * rows;
            let (eq_c, eq_y) = (elements(width, 310), elements(rows, 311));
            let rho = elements(2, 312);
            for bits in [1usize, 2] {
                let pending = if bits == 1 {
                    Pending::One(rho[0])
                } else {
                    Pending::Two(rho[0], rho[1])
                };
                let (l, r) = (elements((4 << bits) * x, 313), elements((4 << bits) * x, 314));
                // The single folds, the older challenge on the higher bit.
                let fold = |t: &[Gf]| -> Vec<Gf> {
                    let once = halve(t, rho[0]);
                    if bits == 1 { once } else { halve(&once, rho[1]) }
                };
                let (fl, fr) = (fold(&l), fold(&r));
                let want_l = weigh(&fl, &eq_c);
                let want = grid_ref(&want_l, &fr, &vec![Gf::one(); width], &eq_y);
                for (left, lt) in [(Left::Weigh, l.clone()), (Left::Weighted, weigh(&l, &eq_c))] {
                    let (mut gl, mut gr) = (lt.clone(), r.clone());
                    let w = Weights {
                        eq_c: &eq_c,
                        eq_y: &eq_y,
                    };
                    let grid = window_pass(&mut gl, &mut gr, pending, w, left);
                    let label = format!("width {width} rows {rows} bits {bits} {left:?}");
                    assert_eq!(grid.0, want, "grid {label}");
                    assert_eq!(&gl[..4 * x], &want_l[..], "left {label}");
                    assert_eq!(&gr[..4 * x], &fr[..], "right {label}");
                    assert_eq!(&gl[4 * x..], &lt[4 * x..], "left tail {label}");
                    assert_eq!(&gr[4 * x..], &r[4 * x..], "right tail {label}");
                }
            }
        }
    }

    /// A round over two pending challenges gives the sums and the folded
    /// table of the single fold of the older challenge followed by the
    /// fused round of the newer, on a weighted left half: in-tree rows and
    /// flat runs, either endpoint.
    #[test]
    fn fold2_round_matches_the_fused_round() {
        for (width, rows) in [
            (1usize, 1usize),
            (3, 1),
            (8, 2),
            (64, 4),
            (300, 3),
            (1024, 1),
            (5000, 1),
        ] {
            let h = width * rows;
            let (eq_c, eq_y) = (elements(width, 320), elements(rows, 321));
            let (ra, rb) = (elements(1, 322)[0], elements(1, 323)[0]);
            let (l, r) = (weigh(&elements(8 * h, 324), &eq_c), elements(8 * h, 325));
            let w = Weights {
                eq_c: &eq_c,
                eq_y: &eq_y,
            };
            for send_one in [false, true] {
                let (mut wl, mut wr) = (halve(&l, ra), halve(&r, ra));
                let want = {
                    let (q01_l, q23_l) = wl.split_at_mut(2 * h);
                    let (q0_l, q1_l) = q01_l.split_at_mut(h);
                    let (q2_l, q3_l) = q23_l.split_at(h);
                    let (q01_r, q23_r) = wr.split_at_mut(2 * h);
                    let (q0_r, q1_r) = q01_r.split_at_mut(h);
                    let (q2_r, q3_r) = q23_r.split_at(h);
                    fused_fold_round(
                        q0_l,
                        q1_l,
                        q2_l,
                        q3_l,
                        q0_r,
                        q1_r,
                        q2_r,
                        q3_r,
                        rb,
                        w,
                        send_one,
                        Left::Weighted,
                    )
                };
                let (mut gl, mut gr) = (l.clone(), r.clone());
                let got = fold2_round(&mut gl, &mut gr, ra, rb, w, send_one);
                let label = format!("width {width} rows {rows} send_one {send_one}");
                assert_eq!(got, want, "sums {label}");
                assert_eq!(&gl[..2 * h], &wl[..2 * h], "left {label}");
                assert_eq!(&gr[..2 * h], &wr[..2 * h], "right {label}");
                assert_eq!(&gl[2 * h..], &l[2 * h..], "left tail {label}");
                assert_eq!(&gr[2 * h..], &r[2 * h..], "right tail {label}");
            }
        }
    }

    /// The kernels match the portable ones: the folds with and without
    /// weighing, the grid, the weighted round sums at either endpoint.
    #[test]
    fn double_kernels_match_the_reference() {
        for n in [0usize, 1, 2, 3, 7, 64, 65, 257] {
            let v: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 330 + i)).collect();
            let w = elements(n, 334);
            let rho = elements(2, 335);
            let rho3 = [rho[0], rho[1], rho[0] * rho[1]];
            for weigh in [None, Some(&w[..])] {
                let (mut got, mut want) = (v[0].clone(), v[0].clone());
                fold1_run(&mut got, &v[1], &rho[0], weigh);
                match weigh {
                    Some(w) => generic::fold1_run::<true>(&mut want, &v[1], &rho[0], w),
                    None => generic::fold1_run::<false>(&mut want, &v[1], &rho[0], &[]),
                }
                assert_eq!(got, want, "fold1 n {n} weigh {}", weigh.is_some());
                let (mut got, mut want) = (v[0].clone(), v[0].clone());
                fold2_run(&mut got, [&v[1], &v[2], &v[3]], &rho3, weigh);
                match weigh {
                    Some(w) => {
                        generic::fold2_run::<true>(&mut want, [&v[1], &v[2], &v[3]], &rho3, w)
                    }
                    None => {
                        generic::fold2_run::<false>(&mut want, [&v[1], &v[2], &v[3]], &rho3, &[])
                    }
                }
                assert_eq!(got, want, "fold2 n {n} weigh {}", weigh.is_some());
            }
            let r: Vec<Vec<Gf>> = (0..4).map(|i| elements(n, 340 + i)).collect();
            let lq: [&[Gf]; 4] = std::array::from_fn(|k| &v[k][..]);
            let rq: [&[Gf]; 4] = std::array::from_fn(|k| &r[k][..]);
            assert_eq!(backend::grid_run(lq, rq), generic::grid_run(lq, rq), "grid n {n}");
            for send_one in [false, true] {
                let got = backend::weighted_sums_run(&v[0], &v[1], &r[0], &r[1], send_one);
                let want = generic::weighted_sums_run(&v[0], &v[1], &r[0], &r[1], send_one);
                assert_eq!(got, want, "weighted sums n {n} send_one {send_one}");
            }
        }
    }

    /// Two rounds per pass prove the same as one: the same bytes, point
    /// and claim — from a plain start (the left half weighed by the first
    /// window), from a pending fold, from a weighted half; with odd and even
    /// in-tree counts; with a coordinate 0 at, next to and inside the
    /// in-tree rounds (single-round fallbacks) and column coordinates 0 or 1
    /// (a layer that cannot weigh, so never windowed); with one window per
    /// layer and with every eligible pass windowed.
    #[test]
    fn dense_windows_prove_identically() {
        for (tree, s) in [
            (1usize, 3usize),
            (2, 1),
            (3, 4),
            (4, 6),
            (5, 2),
            (6, 7),
            (7, 3),
            (8, 1),
            (9, 2),
            (3, 0),
            (0, 4),
        ] {
            let total = tree + s;
            let mut specials: Vec<Option<(usize, Gf)>> = vec![None];
            if s > 0 {
                specials.push(Some((s / 2, Gf::zero())));
                specials.push(Some((s / 2, Gf::one())));
            }
            for k in [s, s + 1, s + 2, s + 3, total.saturating_sub(2), total - 1] {
                if k >= s && k < total && !specials.contains(&Some((k, Gf::zero()))) {
                    specials.push(Some((k, Gf::zero())));
                }
            }
            for special in specials {
                let seed = (0x51ED_2701 ^ (tree * 131 + s)) as u64;
                let mut external = elements(total, seed);
                if let Some((k, value)) = special {
                    external[k] = value;
                }
                let point: Point = external.iter().rev().copied().collect();
                let run = |l: &[Gf],
                           r: &[Gf],
                           first: usize,
                           pending: Option<Gf>,
                           weighing: Weighing,
                           forced: Forced| {
                    let (mut l, mut r) = (l.to_vec(), r.to_vec());
                    let mut ps = build_kernel_prover(b"dense-windows/v1", b"instance");
                    let next_point: VecDeque<Gf> = point.iter().take(first).copied().collect();
                    FORCED.set(Some(forced));
                    let (p, claim) = prove_dense_rounds(
                        &mut ps,
                        point.clone(),
                        &mut l,
                        &mut r,
                        first,
                        pending,
                        Gf::one(),
                        next_point,
                        s,
                        weighing,
                    );
                    FORCED.set(None);
                    (p, claim, ps.finish().narg_string)
                };
                let l = elements(1usize << total, seed + 2);
                let r = elements(1usize << total, seed + 4);
                let rho = elements(1, seed + 6)[0];
                for weighing in [Weighing::Off, Weighing::On] {
                    let label = format!("tree={tree} s={s} special={special:?} {weighing:?}");
                    let want = run(&l, &r, 0, None, weighing, Forced::Never);
                    for forced in [Forced::Once, Forced::Always] {
                        assert!(
                            run(&l, &r, 0, None, weighing, forced) == want,
                            "plain start {label} {forced:?}"
                        );
                    }
                    if tree == 0 {
                        continue;
                    }
                    let want = run(&l, &r, 1, Some(rho), weighing, Forced::Never);
                    for forced in [Forced::Once, Forced::Always] {
                        assert!(
                            run(&l, &r, 1, Some(rho), weighing, forced) == want,
                            "pending start {label} {forced:?}"
                        );
                    }
                }
                if tree > 0 && weighable(&external, s) {
                    let eq_c = eq_table(&external[..s]);
                    let weighted = weigh(&l, &eq_c);
                    let want = run(&l, &r, 1, Some(rho), Weighing::Off, Forced::Never);
                    for forced in [Forced::Once, Forced::Always] {
                        let got = run(&weighted, &r, 1, Some(rho), Weighing::Carried, forced);
                        assert!(
                            got == want,
                            "carried tree={tree} s={s} special={special:?} {forced:?}"
                        );
                    }
                }
            }
        }
    }

    /// A random grid of `2^t` rows and `2^s` columns, packed 64 columns to
    /// a word (bits past the last column zero), and random row images.
    fn random_grid(t: usize, s: usize, seed: u64) -> (Vec<Vec<u64>>, Vec<Gf>) {
        let mut state = seed | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let cols = 1usize << s;
        let packed = (0..cols.div_ceil(64))
            .map(|g| {
                let live = (cols - 64 * g).min(64);
                let mask = u64::MAX >> (64 - live);
                (0..1usize << t).map(|_| next() & mask).collect()
            })
            .collect();
        let images = (0..1usize << t)
            .map(|_| Gf::from_polynomial_words([next(), next()]))
            .collect();
        (packed, images)
    }

    /// Two dense rounds per pass prove the same through a whole forest:
    /// same point, claim and transcript bytes, on the table-driven levels'
    /// tails (a fold pending at entry, the left half carried weighted),
    /// level 4, the levels above it and the materialised small-`t` path,
    /// with one window per layer and with every eligible pass windowed.
    #[test]
    fn double_fold_proves_identically() {
        for (t, s) in [
            (4usize, 5usize),
            (5, 6),
            (6, 3),
            (7, 7),
            (8, 6),
            (9, 10),
            (10, 8),
            (11, 7),
            (12, 5),
        ] {
            let (packed, images) = random_grid(t, s, (t * 7001 + s) as u64);
            let zeta = elements(s, (0x0d0b_1e5f ^ (t * 53 + s)) as u64);
            let mode = PatternMode {
                nibble: true,
                nibble_from: 0,
            };
            for weighing in [Weighing::Off, Weighing::On] {
                let prove = |forced: Forced| {
                    let forest = Forest::new(t, s, &packed, &images)
                        .with_patterns(mode)
                        .with_weighing(weighing);
                    let mut ps = build_kernel_prover(b"forest-double/v1", b"instance");
                    FORCED.set(Some(forced));
                    let (point, claim) = forest.prove(&mut ps, &zeta);
                    FORCED.set(None);
                    (point, claim, ps.finish().narg_string)
                };
                let want = prove(Forced::Never);
                for forced in [Forced::Once, Forced::Always] {
                    let got = prove(forced);
                    let label = format!("t={t} s={s} {weighing:?} {forced:?}");
                    assert_eq!((&got.0, &got.1), (&want.0, &want.1), "{label}");
                    assert!(got.2 == want.2, "transcript {label}");
                }
            }
        }
    }

    /// The two tests above in pools on both sides of the first round's
    /// weighing: up to [`WEIGH_FIRST_ROUND_MAX_THREADS`] threads a layer's
    /// first round weighs the left half and the window after it takes a
    /// weighted half, beyond it the window takes the weights in itself. The
    /// default pool, as wide as the machine, covers only one of the two.
    ///
    /// [`WEIGH_FIRST_ROUND_MAX_THREADS`]: crate::bitz::gkr::WEIGH_FIRST_ROUND_MAX_THREADS
    #[cfg(feature = "parallel")]
    #[test]
    fn windows_prove_identically_in_narrow_and_wide_pools() {
        let narrow = crate::bitz::gkr::WEIGH_FIRST_ROUND_MAX_THREADS;
        for threads in [1, narrow, narrow + 1] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                dense_windows_prove_identically();
                double_fold_proves_identically();
            });
        }
    }
}
