//! Parallel iteration macros that conditionally use rayon when the "parallel"
//! feature is enabled.
//!
//! These macros provide a convenient way to switch between parallel and
//! sequential iteration without changing the calling code - just enable/disable
//! the "parallel" cargo feature.

/// Conditionally iterate over a slice in parallel.
///
/// When the "parallel" feature is enabled, uses `par_iter()` from rayon.
/// Otherwise, uses standard `iter()`.
#[macro_export]
macro_rules! cfg_iter {
    ($e:expr, $min_len:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_iter().with_min_len($min_len);

        #[cfg(not(feature = "parallel"))]
        let result = $e.iter();

        result
    }};
    ($e:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_iter();

        #[cfg(not(feature = "parallel"))]
        let result = $e.iter();

        result
    }};
}

/// Conditionally iterate mutably over a slice in parallel.
///
/// When the "parallel" feature is enabled, uses `par_iter_mut()` from rayon.
/// Otherwise, uses standard `iter_mut()`.
#[macro_export]
macro_rules! cfg_iter_mut {
    ($e:expr, $min_len:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_iter_mut().with_min_len($min_len);

        #[cfg(not(feature = "parallel"))]
        let result = $e.iter_mut();

        result
    }};
    ($e:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_iter_mut();

        #[cfg(not(feature = "parallel"))]
        let result = $e.iter_mut();

        result
    }};
}

/// Conditionally consume and iterate over a collection in parallel.
///
/// When the "parallel" feature is enabled, uses `into_par_iter()` from rayon.
/// Otherwise, uses standard `into_iter()`.
#[macro_export]
macro_rules! cfg_into_iter {
    ($e:expr, $min_len:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.into_par_iter().with_min_len($min_len);

        #[cfg(not(feature = "parallel"))]
        let result = $e.into_iter();

        result
    }};
    ($e:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.into_par_iter();

        #[cfg(not(feature = "parallel"))]
        let result = $e.into_iter();

        result
    }};
}

/// Conditionally iterate over chunks of a slice in parallel.
///
/// When the "parallel" feature is enabled, uses `par_chunks()` from rayon.
/// Otherwise, uses standard `chunks()`.
#[macro_export]
macro_rules! cfg_chunks {
    ($e:expr, $size:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_chunks($size);

        #[cfg(not(feature = "parallel"))]
        let result = $e.chunks($size);

        result
    }};
}

/// Conditionally iterate mutably over chunks of a slice in parallel.
///
/// When the "parallel" feature is enabled, uses `par_chunks_mut()` from rayon.
/// Otherwise, uses standard `chunks_mut()`.
#[macro_export]
macro_rules! cfg_chunks_mut {
    ($e:expr, $size:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_chunks_mut($size);

        #[cfg(not(feature = "parallel"))]
        let result = $e.chunks_mut($size);

        result
    }};
}

/// Conditionally extend a collection from an iterator.
///
/// When the "parallel" feature is enabled, uses `par_extend()` from rayon.
/// Otherwise, uses standard `extend()`.
#[macro_export]
macro_rules! cfg_extend {
    ($e:expr, $i:expr) => {{
        #[cfg(feature = "parallel")]
        let result = $e.par_extend($i);

        #[cfg(not(feature = "parallel"))]
        let result = $e.extend($i);

        result
    }};
}

/// Conditionally fork expressions into parallel tasks using `rayon::join`.
///
/// When the "parallel" feature is enabled, uses right-leaning nested
/// `rayon::join` calls to execute all expressions concurrently. Otherwise,
/// evaluates them sequentially.
///
/// Returns a right-nested pair tree: 2 items → `(A, B)`,
/// 3 items → `(A, (B, C))`, 4 items → `(A, (B, (C, D)))`, etc.
/// The shape is identical in both parallel and sequential mode.
///
/// (Unfortunately, we can't flatten the result into a tuple of all items using
/// just `macro_rules`)
#[macro_export]
macro_rules! cfg_join {
    ($a:expr, $b:expr $(,)?) => {{
        #[cfg(feature = "parallel")]
        let result = rayon::join(|| $a, || $b);

        #[cfg(not(feature = "parallel"))]
        let result = ($a, $b);

        result
    }};
    ($first:expr, $($rest:expr),+ $(,)?) => {{
        #[cfg(feature = "parallel")]
        let result = rayon::join(
            || $first,
            || cfg_join!($($rest),+),
        );

        #[cfg(not(feature = "parallel"))]
        let result = ($first, cfg_join!($($rest),+));

        result
    }};
}

/// A pool of `threads` threads whose workers have the 8 MB stacks of flock's
/// pools: flock's all-core pool when that is its width, else one of this
/// library's own, which lives as long as the process. `None` if its threads
/// cannot be started.
#[cfg(feature = "parallel")]
fn pool_of(threads: usize, name: &'static str) -> Option<&'static rayon::ThreadPool> {
    let flock = flock_core::all_core_pool();
    if flock.current_num_threads() == threads {
        return Some(flock);
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .thread_name(move |i| format!("{name}-{i}"))
        .build()
        .ok()
        .map(|pool| &*Box::leak(Box::new(pool)))
}

/// The pools a lone caller's work runs in. Their widths come from rayon's
/// global pool, whose thread count is the one the application chose for
/// this library (`RAYON_NUM_THREADS`, a global pool it built itself, or the
/// machine's cores), so they are never wider than it. (flock's largest
/// Merkle trees and transforms still hop to its all-core pool, which reads
/// `RAYON_NUM_THREADS` only, as they did from the global pool.) They are
/// not the global pool itself: its workers have the stacks the application
/// gave them, 2 MB by default, and the caller's task would sit on one of
/// them below the kernels' frames.
#[cfg(feature = "parallel")]
struct Pools {
    /// For the caller's task: as many threads as the global pool, but no
    /// more than the machine has performance cores. `None` if they could
    /// not be started; the caller then stays on its thread.
    narrow: Option<&'static rayon::ThreadPool>,
    /// For the task's large blocks ([`wide`]): as many threads as the
    /// global pool. `None` when `narrow` has them all (a machine of equal
    /// cores, or a global pool no wider than the performance cores).
    wide: Option<&'static rayon::ThreadPool>,
}

#[cfg(feature = "parallel")]
static POOLS: std::sync::OnceLock<Pools> = std::sync::OnceLock::new();

#[cfg(feature = "parallel")]
impl Pools {
    /// To be called from a thread outside every pool: there
    /// `rayon::current_num_threads` is the global pool's, and it builds that
    /// pool as the caller's first parallel region would.
    fn get() -> &'static Self {
        POOLS.get_or_init(|| {
            let threads = rayon::current_num_threads();
            let performance = threads.min(flock_core::perf_core_count_cached());
            let narrow = pool_of(performance, "bitz-narrow");
            let wide = if narrow.is_some() && threads > performance {
                pool_of(threads, "bitz-wide")
            } else {
                None
            };
            Self { narrow, wide }
        })
    }
}

/// `pool.install(task)` with the caller's tracing context on the pool
/// thread: its subscriber, and its track in the span collector's records
/// ([`crate::observability::Track`]), so the spans `task` enters are
/// recorded as they were on the calling thread.
#[cfg(feature = "parallel")]
fn install<R: Send>(pool: &rayon::ThreadPool, task: impl FnOnce() -> R + Send) -> R {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    #[cfg(feature = "span-metrics")]
    let track = crate::observability::Track::current();
    pool.install(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            #[cfg(feature = "span-metrics")]
            let result = track.adopt(task);
            #[cfg(not(feature = "span-metrics"))]
            let result = task();
            result
        })
    })
}

/// The callers inside [`in_pool`] that came from outside every pool, and
/// when two of them were last inside at once.
#[cfg(feature = "parallel")]
mod callers {
    use std::cell::Cell;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Instant;

    static INSIDE: AtomicUsize = AtomicUsize::new(0);
    /// Nanoseconds from `EPOCH` to the last overlap, plus one; 0 is "never".
    static OVERLAP: AtomicU64 = AtomicU64::new(0);
    /// How long after an overlap the callers still stay on their own threads.
    const QUIET_NANOS: u64 = 1_000_000_000;

    thread_local! {
        /// This thread is inside `in_pool` already (a prover that calls
        /// another entry point): not a second caller.
        static NESTED: Cell<bool> = const { Cell::new(false) };
    }

    fn now() -> u64 {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let nanos = EPOCH.get_or_init(Instant::now).elapsed().as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX - 1) + 1
    }

    /// A caller's stay inside `in_pool`, ended on drop.
    pub(super) struct Stay {
        /// No other caller is inside and none has overlapped with another
        /// for `QUIET_NANOS`: this one may move into the pool.
        pub(super) alone: bool,
    }

    impl Drop for Stay {
        fn drop(&mut self) {
            INSIDE.fetch_sub(1, Ordering::Release);
            NESTED.set(false);
        }
    }

    /// `None` when the current thread is inside already.
    pub(super) fn enter() -> Option<Stay> {
        if NESTED.replace(true) {
            return None;
        }
        let others = INSIDE.fetch_add(1, Ordering::AcqRel);
        let now = now();
        let alone = if others > 0 {
            OVERLAP.store(now, Ordering::Relaxed);
            false
        } else {
            let last = OVERLAP.load(Ordering::Relaxed);
            last == 0 || now.saturating_sub(last) >= QUIET_NANOS
        };
        Some(Stay { alone })
    }
}

/// Runs `task` on a worker thread of the narrow pool ([`Pools`]: the
/// performance cores, or fewer threads if the application's global pool has
/// fewer) and returns its result, when the caller is the only one proving
/// or verifying. On a pool worker already, with other callers at work, or
/// without the `parallel` feature, it just calls `task` on the current
/// thread.
///
/// Two things are gained. A parallel iterator started from a thread outside
/// a pool is injected into the pool as one job, and the caller sleeps on a
/// mutex and condition variable until a worker has finished it: a proof runs
/// thousands of short parallel regions, so a prover called from an
/// application thread pays that hand-off (two thread wake-ups) once per
/// region. Entering a pool once, at the top of `commit`, `prove` and
/// `verify`, pays it once per call. And most of those regions are small:
/// spread over every core of a machine with two kinds of cores, their tasks
/// are stolen by the slower cores of another cache cluster, and the region
/// waits for those. They run on the performance cores; the blocks large
/// enough to gain from every core say so with [`wide`]. The values computed
/// and their order are unchanged.
///
/// Only a caller that is alone moves. A worker that waits for a stolen job
/// runs whatever else is queued, which could be another caller's whole task,
/// nested on its stack, so the pool takes one task at a time; and a prover in
/// the pool next to provers on the global pool is slower than all of them on
/// the global pool (several application threads proving at once keep that
/// pool busy, which is what a lone prover lacks). So a caller that finds
/// another one inside stays on its thread, as every caller did before, and
/// so does every caller for a second after such an overlap.
///
/// Thread-local state of the calling thread is not visible to `task` when it
/// moves, the tracing context excepted ([`install`]); the call sites sit
/// below every other such state in this crate.
#[inline]
pub fn in_pool<R: Send>(task: impl FnOnce() -> R + Send) -> R {
    #[cfg(feature = "parallel")]
    {
        if rayon::current_thread_index().is_none()
            && let Some(stay) = callers::enter()
        {
            if stay.alone
                && let Some(pool) = Pools::get().narrow
            {
                return install(pool, task);
            }
            return task();
        }
    }
    task()
}

/// Runs `task` on every thread the application gave the library: in the
/// wide pool ([`Pools`]) when the current thread is a worker of the narrow
/// pool of [`in_pool`] and that pool is the narrower one, on the current
/// thread otherwise. For the blocks of work whose parallel regions are large
/// and flat enough to drain around the slower cores; the switch costs two
/// thread wake-ups.
#[inline]
pub fn wide<R: Send>(task: impl FnOnce() -> R + Send) -> R {
    #[cfg(feature = "parallel")]
    {
        if let Some(pools) = POOLS.get()
            && let (Some(narrow), Some(wide)) = (pools.narrow, pools.wide)
            && narrow.current_thread_index().is_some()
        {
            return install(wide, task);
        }
    }
    task()
}

/// [`wide`] when `large`, else `task` where it is.
#[inline]
pub fn wide_if<R: Send>(large: bool, task: impl FnOnce() -> R + Send) -> R {
    if large { wide(task) } else { task() }
}

/// The sizes (as `log2`) from which the prover's blocks run [`wide`]: below
/// them the six-or-so performance cores are faster than all the cores,
/// because the block's parallel regions are too short for the slower cores
/// to help before the fast ones are done. Measured on an Apple M5 Pro (6
/// performance and 12 slower cores, 18 threads unless said otherwise) at
/// `n = 20..30`, each block narrow against wide; a wrong value costs speed
/// only.
pub mod wide_from {
    /// A table-driven forest level (levels 0 to 3), by the committed bits
    /// `2^{t+s}`: each of them reads every bit.
    pub const TABLE_LEVEL_BITS: usize = 25;
    /// A dense forest level (level 4 and up), by its entries `2^{t+s−ℓ}`.
    pub const DENSE_LEVEL_ENTRIES: usize = 21;
    /// One pass over the committed bits (the build of the upper levels, the
    /// nibble rows, the column folds and the sumcheck's row fold), by the
    /// committed bits.
    pub const PASS_BITS: usize = 26;
    /// The sumcheck's column combination, by the committed bits: narrow it
    /// took 0.31 to 0.33 ms at `n = 26` against 0.36 to 0.43 wide; at
    /// `n = 27` the two measured alike, and at `n = 28` it took 0.92 ms wide
    /// against 1.14 narrow.
    pub const COMBINE_BITS: usize = 27;
    /// The commitment (encoding and Merkle tree), by the committed bits.
    pub const COMMIT_BITS: usize = 25;
    /// The committed bits from which the commitment runs narrow again:
    /// flock's Merkle tree and transform still hop to all cores by their
    /// own size gates, and the rest of the commitment is faster on the
    /// performance cores (on all cores, the copy into the packed message
    /// alone took 0.5 ms longer at `n = 28` than on one thread). Narrow,
    /// the commitment took 10.6 to 10.8 ms at `n = 28` against 12.2 to 12.3
    /// wide on 18 threads (11.9 against 13.5 on 8, 11.2 against 12.3 on
    /// 12), 22.0 against 23.6 at `n = 29` and 33.6 against 38.5 at
    /// `n = 30`; at `n = 27` it took 3.97 ms against 2.93 wide on 18
    /// threads, 4.43 against 3.94 on 8.
    pub const COMMIT_NARROW_BITS: usize = 28;
    /// The least committed bits at which the commitment enters a pool at
    /// all: below, flock's own size gates keep the encoding and the tree on
    /// one thread, and the move would only add its hand-off (14 µs on the
    /// 0.21 ms commitment of `2^20` bits).
    pub const COMMIT_POOL_BITS: usize = 21;
    /// The ring switch, by the committed bits: at `n = 27` it took 1.04 to
    /// 1.20 ms wide against 1.28 to 1.35 narrow; at `n = 26` the two
    /// measured alike (0.74 ms wide, 0.71 to 0.78 narrow).
    pub const RING_SWITCH_BITS: usize = 27;
}
