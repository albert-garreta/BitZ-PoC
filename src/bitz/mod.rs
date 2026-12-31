//! BitZ's integer polynomial commitment scheme (protocol id `bitz/v1`).
//! Integer exponent folds and a batched product GKR reduce each claim to a
//! binary inner product, followed by ring switching and a Flock Ligerito
//! opening. Direct, virtual and structured openings share these primitives.
//!
//! The implementation originated from `worldfnd/f2z-benchmark` at `0c75fd8`
//! (`bitz-k4`). It also binds the complete initial claim and enforces the
//! configured native challenge schedule. Transcript domain labels use `bitz`;
//! proofs generated with the historical labels must be regenerated. The
//! upstream implementation is not a separate backend.
//!
//! Protocol layers:
//! - [`transcript`]: the spongefish wrapper with the hint channel.
//! - [`params`]: shape and parameter gates, the linear claim, the frames.
//! - [`fold`]: step 3, the integer column folds and the batching point.
//! - [`gkr`]: step 4, the batched grand-product GKR.
//! - [`reduce`]: the reduction of the GKR exit claim to an inner product.
//! - [`sumcheck`]: the dense degree-2 sumcheck to one MLE claim.
//! - [`pcs`]: step 6, statement binding, ring switch and the Ligerito
//!   opening through the BitZ transcript adapter.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss
)]

pub mod chained;
pub mod codec;
pub mod fold;
pub mod forest;
pub mod gkr;
pub(crate) mod grinding;
pub(crate) mod kernels;
pub mod logarithmic;
pub mod params;
pub mod pcs;
pub mod reduce;
pub mod split;
pub mod sumcheck;
pub mod transcript;
pub mod virt;

use crate::ligerito_flock::FlockCommitHint;
use crate::utils::parallel::{wide_from, wide_if};
use field::Gf128 as Gf;

pub use params::{BitZParams, LinearClaim, ParamsError, Root, Shape, ShapeError, SumClaimGf};
pub use pcs::{OpeningQuery, Pcs, StatementBinding};
pub use transcript::{Proof, ProverState, VerifierState, build_prover, build_verifier};
pub use chained::{ChainedError, ChainedGeometry, ChainedStatement};
pub use virt::{VirtualError, VirtualStatement};

/// A fixed-base exponentiation table over the generator
/// (`field::FixedBasePow` with public, variable-time exponents — every
/// exponent it sees is a transcript value or a sent fold).
///
/// The default `(smallest_generator(), WINDOW)` table is shared process-wide
/// via `OnceLock`, avoiding rebuilding 4,080 field multiplies on every call to
/// `BitZVerifier::new` / `BitZProver::new`.
pub struct FixedBasePow(std::sync::Arc<field::FixedBasePow<field::Gf128Ops, 2>>);

impl FixedBasePow {
    pub fn new(alpha: Gf, _max_bits: usize, window: usize) -> Self {
        static DEFAULT_COMB: std::sync::OnceLock<
            std::sync::Arc<field::FixedBasePow<field::Gf128Ops, 2>>,
        > = std::sync::OnceLock::new();
        let default_gen: Gf = crate::pcs::smallest_generator().into();
        if alpha == default_gen && window == WINDOW {
            let table = DEFAULT_COMB.get_or_init(|| {
                std::sync::Arc::new(field::FixedBasePow::new_public(
                    field::Gf128Ops,
                    default_gen,
                    WINDOW,
                ))
            });
            return Self(std::sync::Arc::clone(table));
        }
        Self(std::sync::Arc::new(field::FixedBasePow::new_public(
            field::Gf128Ops,
            alpha,
            window,
        )))
    }

    #[inline]
    pub fn pow(&self, exp: u128) -> Gf {
        self.0
            .pow_public(&field::Uint::<2>::from_words([exp as u64, (exp >> 64) as u64]))
    }

    /// [`Self::pow`] for a caller whose exponents are below `2^64` (7 muls).
    #[inline]
    pub fn pow_below_2_64(&self, exp: u128) -> Gf {
        self.0.pow_public_below_2_64(&field::Uint::<2>::from_words([
            exp as u64,
            (exp >> 64) as u64,
        ]))
    }

    /// [`Self::pow`] for a caller whose exponents are below `2^112`: the same
    /// power for every exponent, with two multiplications fewer below the
    /// bound.
    #[inline]
    pub fn pow_below_2_112(&self, exp: u128) -> Gf {
        self.0.pow_public_below_2_112(&field::Uint::<2>::from_words([
            exp as u64,
            (exp >> 64) as u64,
        ]))
    }

    /// [`Self::pow`] for a caller whose exponents are below `2^120` (14 muls).
    #[inline]
    pub fn pow_below_2_120(&self, exp: u128) -> Gf {
        self.0.pow_public_below_2_120(&field::Uint::<2>::from_words([
            exp as u64,
            (exp >> 64) as u64,
        ]))
    }
}

/// The comb window: `FixedBasePow` covers the full 128-bit exponent range
/// either way; the window only trades table size against multiplies.
pub const WINDOW: usize = 8;

/// The prover's derived setup: the parameters and the comb over the
/// generator.
pub struct BitZProver {
    params: BitZParams,
    comb: FixedBasePow,
}

/// The verifier's derived setup, the same two things.
pub struct BitZVerifier {
    params: BitZParams,
    comb: FixedBasePow,
}

/// A proof the prover cannot produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProveError {
    /// The bit rows are not the length the shape calls for.
    Witness,
    /// The fold round failed.
    Fold(fold::SendError),
    /// The derived GKR weight counts do not match the table shape.
    Reduction(params::ClaimError),
    /// The opening failed, so the reduction's claim was never discharged.
    Opening(pcs::ProveError),
    /// The virtual statement, map or parameters do not fit.
    Virtual(virt::VirtualError),
    /// The structured (chained-map) statement does not fit.
    Chained(chained::ChainedError),
}

/// A proof the verifier rejects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    /// The fold round failed its own checks.
    Fold(fold::ReceiveError),
    /// The reduction failed.
    Reduction(reduce::ReduceError),
    /// The opening did not discharge the reduction's claim.
    Opening(pcs::VerifyError),
    /// A stream held bytes the protocol never read.
    TrailingData,
    /// The virtual statement, map or parameters do not fit.
    Virtual(virt::VirtualError),
    /// The structured (chained-map) statement does not fit.
    Chained(chained::ChainedError),
}

impl BitZProver {
    pub fn new(params: BitZParams, window: usize) -> Self {
        let comb = FixedBasePow::new(params.generator(), 128, window);
        Self { params, comb }
    }

    pub fn params(&self) -> &BitZParams {
        &self.params
    }

    pub(crate) fn comb(&self) -> &FixedBasePow {
        &self.comb
    }

    /// Bind the root, parameters, and claim, then fold,
    /// reduce through GKR, open.
    ///
    /// `rows` are the committed per-column bit rows (the layout
    /// [`crate::ligerito_flock::commit_rs_ligerito_rows`] takes), `hint` the
    /// commitment they produced under `pcs`. `ood` is an out-of-domain
    /// evaluation claim `MLE[P](point) = y` on the packed message that a
    /// composed caller bound before its own challenges (the crate's Round
    /// 0); it is batched into the final Ligerito opening. `None` omits that
    /// claim for configurations that do not use Round 0.
    pub fn prove(
        &self,
        claim: &LinearClaim,
        pcs: &Pcs,
        hint: &FlockCommitHint,
        transcript: &mut ProverState,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        crate::utils::parallel::in_pool(|| self.prove_in_pool(claim, pcs, hint, transcript, ood))
    }

    fn prove_in_pool(
        &self,
        claim: &LinearClaim,
        pcs: &Pcs,
        hint: &FlockCommitHint,
        transcript: &mut ProverState,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), ProveError> {
        let shape = *self.params.shape();
        let rows = hint.rows();
        if rows.len() != shape.columns()
            || rows.iter().any(|row| row.len() * 64 != shape.rows())
        {
            return Err(ProveError::Witness);
        }
        let root = Root(*hint.root());

        // The claim must be bound before the fold challenge: otherwise a
        // prover can choose its row weights after seeing that challenge.
        transcript.public_message(&root.0);
        transcript.public_message(&self.params);
        claim.absorb_into(transcript);

        // Steps 3 and 4: integer column folds, then GKR to a factored bit claim.
        // The forest's nibble rows come first: the folds read them too.
        trace_start();
        let started = std::time::Instant::now();
        let nibble = {
            let started = std::time::Instant::now();
            let nibble_wide = shape.log_rows() + shape.log_columns() >= wide_from::PASS_BITS;
            let nibble = wide_if(nibble_wide, || {
                forest::nibble_rows_for(shape.log_rows(), shape.log_columns(), hint.packed_cols())
            });
            if nibble.is_some() {
                trace("  nibble rows", started);
            }
            nibble
        };
        let shape = *self.params.shape();
        let binary = (shape.log_rows(), shape.log_columns());
        let native = pcs.native_schedule(Some(shape), Some(binary), ood)
            .map_err(|_| ProveError::Opening(crate::bitz::pcs::ProveError::Internal))?;
        transcript.start_native(native)
            .map_err(|_| ProveError::Opening(crate::bitz::pcs::ProveError::Internal))?;
        let fold = self
            .send_fold_with(claim, rows, nibble.as_ref(), transcript)
            .map_err(ProveError::Fold)?;
        trace("fold+images", started);
        let started = std::time::Instant::now();
        let query = reduce::gkr_reduce_prove_with(transcript, &fold, &shape, hint, nibble)
            .map_err(ProveError::Reduction)?;
        trace("gkr", started);

        // Step 6: inner-product sumcheck, ring switching, and the opening.
        let started = std::time::Instant::now();
        let result = pcs
            .prove_lin(hint, &query, StatementBinding::Bind, transcript, ood)
            .map_err(ProveError::Opening);
        trace("opening (all)", started);
        result
    }
}

impl BitZVerifier {
    pub fn new(params: BitZParams, window: usize) -> Self {
        let comb = FixedBasePow::new(params.generator(), 128, window);
        Self { params, comb }
    }

    pub fn params(&self) -> &BitZParams {
        &self.params
    }

    pub(crate) fn comb(&self) -> &FixedBasePow {
        &self.comb
    }

    /// Verify the claim, consuming the transcript so both streams
    /// are checked for exhaustion here. `ood` as in [`BitZProver::prove`].
    pub fn verify(
        &self,
        claim: &LinearClaim,
        pcs: &Pcs,
        com: Root,
        transcript: VerifierState<'_>,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        crate::utils::parallel::in_pool(|| self.verify_in_pool(claim, pcs, com, transcript, ood))
    }

    fn verify_in_pool(
        &self,
        claim: &LinearClaim,
        pcs: &Pcs,
        com: Root,
        mut transcript: VerifierState<'_>,
        ood: Option<crate::ligerito_flock::OodClaim<'_>>,
    ) -> Result<(), VerifyError> {
        transcript.public_message(&com.0);
        transcript.public_message(&self.params);
        let row_images = fold::row_images_alongside(self.comb(), claim, self.params.row_bound(), || {
            claim.absorb_into(&mut transcript)
        });

        let started = std::time::Instant::now();
        let shape = *self.params.shape();
        let binary = (shape.log_rows(), shape.log_columns());
        let native = pcs.native_schedule(Some(shape), Some(binary), ood)
            .map_err(|_| VerifyError::Opening(crate::bitz::pcs::VerifyError::Internal))?;
        transcript.start_native(native)
            .map_err(|_| VerifyError::Opening(crate::bitz::pcs::VerifyError::Internal))?;
        let fold = self
            .receive_fold_for_verify_with(claim, row_images, &mut transcript)
            .map_err(VerifyError::Fold)?;
        trace("v: fold", started);
        let started = std::time::Instant::now();
        let query = reduce::gkr_reduce_verify(&mut transcript, &fold, self.params.shape())
            .map_err(VerifyError::Reduction)?;
        trace("v: gkr", started);

        let started = std::time::Instant::now();
        pcs.verify_lin(&com, &query, StatementBinding::Bind, &mut transcript, ood)
            .map_err(VerifyError::Opening)?;
        trace("v: opening", started);

        transcript
            .check_eof()
            .map_err(|_| VerifyError::TrailingData)?;
        Ok(())
    }
}

/// The prover's proof-of-work searches (diagnostic only), per source
/// ([`GRIND_NATIVE`], [`GRIND_FLOCK`], [`GRIND_PIOP`]): see [`GrindTally`].
static GRIND_CLOCK: [std::sync::atomic::AtomicU64; 4 * GRIND_SOURCES] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4 * GRIND_SOURCES];
const GRIND_SOURCES: usize = 3;
/// The native challenge schedule's searches ([`grinding`]).
pub(crate) const GRIND_NATIVE: usize = 0;
/// The Ligerito (Flock) challenges' searches, including work-plan guards.
pub(crate) const GRIND_FLOCK: usize = 1;
/// The Spartan side's boundaries (`piop::spartan::grinding`): the prime and
/// PIOP draws, and Strategy 2's reduction draw.
pub(crate) const GRIND_PIOP: usize = 2;

/// One source of the grinding clock since the last [`take_grind_clock`].
#[derive(Clone, Copy, Debug, Default)]
pub struct GrindTally {
    /// Nanoseconds spent searching.
    pub nanos: u64,
    /// Candidates hashed: `nonce + 1` per search (every search returns the
    /// smallest valid nonce).
    pub hashes: u64,
    /// Searches run.
    pub searches: u64,
    /// Expected candidates, `Σ 2^bits` (each search's rounded to an
    /// integer): the mean cost of the same searches is
    /// `nanos · expected / hashes`.
    pub expected: u64,
}

/// Runs one proof-of-work search expected to hash `expected` candidates
/// (`2^bits`) and adds it to the grinding clock.
pub(crate) fn clock_grind(source: usize, expected: f64, search: impl FnOnce() -> u64) -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let nonce = search();
    let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    GRIND_CLOCK[4 * source].fetch_add(nanos, Relaxed);
    GRIND_CLOCK[4 * source + 1].fetch_add(nonce.saturating_add(1), Relaxed);
    GRIND_CLOCK[4 * source + 2].fetch_add(1, Relaxed);
    // A float-to-integer cast saturates.
    GRIND_CLOCK[4 * source + 3].fetch_add(expected.round() as u64, Relaxed);
    nonce
}

/// Takes and resets the grinding clock: the native schedule, the Ligerito
/// challenges, then the Spartan side.
pub fn take_grind_clock() -> [GrindTally; GRIND_SOURCES] {
    use std::sync::atomic::Ordering::Relaxed;
    std::array::from_fn(|source| {
        let take = |i: usize| GRIND_CLOCK[4 * source + i].swap(0, Relaxed);
        GrindTally { nanos: take(0), hashes: take(1), searches: take(2), expected: take(3) }
    })
}

/// Proof-size accounting: `(stage, narg, hints)`, the bytes a prover had
/// written when each stage ended, recorded only while
/// [`record_size_marks`] is on (diagnostic only).
static SIZE_MARKS: std::sync::Mutex<Option<Vec<(&'static str, usize, usize)>>> =
    std::sync::Mutex::new(None);

/// Starts (`true`, dropping earlier marks) or stops recording size marks.
pub fn record_size_marks(on: bool) {
    if let Ok(mut marks) = SIZE_MARKS.lock() {
        *marks = on.then(Vec::new);
    }
}

/// The size marks recorded so far; recording stays on.
pub fn take_size_marks() -> Vec<(&'static str, usize, usize)> {
    SIZE_MARKS
        .lock()
        .ok()
        .and_then(|mut marks| marks.as_mut().map(std::mem::take))
        .unwrap_or_default()
}

pub(crate) fn size_mark(stage: &'static str, transcript: &ProverState) {
    if let Ok(mut marks) = SIZE_MARKS.lock()
        && let Some(marks) = marks.as_mut()
    {
        let (narg, hints) = transcript.written();
        marks.push((stage, narg, hints));
    }
}

/// Phase timing to stderr when `BITZ_TRACE` is set (diagnostic only), with
/// the minor page faults taken since the previous trace line: fresh pages
/// cost ≈ 0.5 µs each (≈ 30 ms per GB) on this platform and do not
/// parallelise, so the count says how much of a phase is first touch.
pub(crate) fn trace(label: &str, started: std::time::Instant) {
    let elapsed = started.elapsed();
    if let Ok(mut phases) = PHASES.lock() {
        if let Some(recorded) = phases.as_mut() {
            recorded.push((label.trim().to_string(), elapsed));
        }
    }
    if std::env::var_os("BITZ_TRACE").is_some() {
        let faults = minor_faults();
        let previous = LAST_FAULTS.swap(faults, std::sync::atomic::Ordering::Relaxed);
        let delta = faults.saturating_sub(previous);
        eprintln!(
            "bitz: {label:<24} {elapsed:>9.1?}  {:>6.1} MB faulted",
            delta as f64 * 16.0 / 1024.0
        );
    }
}

/// Records a phase the caller timed itself, as [`trace`] records its own.
pub(crate) fn record_phase(label: &str, elapsed: std::time::Duration) {
    if let Ok(mut phases) = PHASES.lock() {
        if let Some(recorded) = phases.as_mut() {
            recorded.push((label.trim().to_string(), elapsed));
        }
    }
    if std::env::var_os("BITZ_TRACE").is_some() {
        eprintln!("bitz: {label:<24} {elapsed:>9.1?}");
    }
}

static LAST_FAULTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The phase timings a bench collects programmatically: while recording
/// is on, every [`trace`] call also appends `(label, elapsed)` here.
static PHASES: std::sync::Mutex<Option<Vec<(String, std::time::Duration)>>> =
    std::sync::Mutex::new(None);

/// Starts (`true`) or stops (`false`) collecting phase timings; starting
/// discards anything collected before.
pub fn record_phases(on: bool) {
    if let Ok(mut phases) = PHASES.lock() {
        *phases = if on { Some(Vec::new()) } else { None };
    }
}

/// The phases recorded since the last call (or since recording started),
/// in completion order, labels trimmed.
pub fn take_phases() -> Vec<(String, std::time::Duration)> {
    PHASES
        .lock()
        .ok()
        .and_then(|mut phases| phases.as_mut().map(std::mem::take))
        .unwrap_or_default()
}

/// Resets the fault baseline so the first trace line of a run counts only
/// its own faults.
pub(crate) fn trace_start() {
    if std::env::var_os("BITZ_TRACE").is_some() {
        LAST_FAULTS.store(minor_faults(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// The process's minor page faults so far (16 KB pages on this platform).
fn minor_faults() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `getrusage` fills the struct for the calling process.
    let ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if ok != 0 {
        return 0;
    }
    // SAFETY: filled by the call above.
    let usage = unsafe { usage.assume_init() };
    usage.ru_minflt as u64
}

/// `eq(r, z)` for one coordinate pair, the way their `poly::eq::eq_eval`
/// computes it: `r·z + (1 − r)(1 − z)`.
pub(crate) fn eq_factor(r: Gf, z: Gf) -> Gf {
    let one = Gf::one();
    r * z + (one - r) * (one - z)
}


#[cfg(test)]
pub(crate) use transcript::{build_kernel_prover, build_kernel_verifier};
