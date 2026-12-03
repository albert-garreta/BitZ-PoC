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

/// The pool a lone caller's task runs in: as wide as rayon's global pool,
/// whose thread count is the one the application chose for this library
/// (`RAYON_NUM_THREADS`, a global pool it built itself, or the machine's
/// cores). Not the global pool itself: its workers have the stacks the
/// application gave them, 2 MB by default, and the task would sit on one of
/// them below the kernels' frames.
///
/// To be called from a thread outside every pool: there
/// `rayon::current_num_threads` is the global pool's, and it builds that
/// pool as the caller's first parallel region would.
#[cfg(feature = "parallel")]
fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<&'static rayon::ThreadPool>> =
        std::sync::OnceLock::new();
    *POOL.get_or_init(|| pool_of(rayon::current_num_threads(), "bitz"))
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

/// Runs `task` on a worker thread of a pool as wide as rayon's global pool
/// ([`pool`]) and returns its result, when the caller is the only one
/// proving or verifying. On a pool worker already, with other callers at
/// work, or without the `parallel` feature, it just calls `task` on the
/// current thread.
///
/// A parallel iterator started from a thread outside a pool is injected into
/// the pool as one job, and the caller sleeps on a mutex and condition
/// variable until a worker has finished it. A proof runs thousands of short
/// parallel regions, so a prover called from an application thread pays that
/// hand-off (two thread wake-ups) once per region. Entering a pool once, at
/// the top of `commit`, `prove` and `verify`, pays it once per call: every
/// region below then takes rayon's worker-local path. The values computed and
/// their order are unchanged.
///
/// Only a caller that is alone moves. A worker that waits for a stolen job
/// runs whatever else is queued, which could be another caller's whole task,
/// nested on its stack, so the pool takes one task at a time; and a prover in
/// one pool next to provers on the global pool is slower than all of them on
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
                && let Some(pool) = pool()
            {
                return install(pool, task);
            }
            return task();
        }
    }
    task()
}
