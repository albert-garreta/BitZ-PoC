//! Typed Fiat--Shamir proof-of-work grinding for Spartan prover messages.
//!
//! A grinding boundary has a type-level protocol domain and a canonical
//! `u64` round index.  Prover and verifier first bind that boundary and the
//! configured difficulty into the current transcript, squeeze a 256-bit seed,
//! and then search/check
//!
//! ```text
//! BLAKE3(seed || nonce.to_le_bytes()).leading_zeros() >= difficulty.
//! ```
//!
//! A difficulty that is not a whole number of bits ([`Difficulty`], in steps
//! of 1/64 bit) replaces the leading-zeros test by a threshold on the hash's
//! first eight bytes, so the expected work is `2^difficulty` hashes instead
//! of the next power of two. Whole-bit difficulties bind and check exactly
//! as before.
//!
//! The nonce is absorbed into the transcript as canonical little-endian bytes
//! before the next Fiat--Shamir challenge is drawn.  The prover scans nonces
//! with the multi-lane SIMD BLAKE3 kernels of [`crate::utils::blake3x4`]; the
//! parallel search returns the smallest hit of the whole scanned prefix of
//! the nonce space, so enabling `parallel` does not change the proof or
//! transcript.

use core::marker::PhantomData;
use field::RingOps;

use thiserror::Error;

use crate::transcript::traits::{ConstTranscribable, GenTranscribable, Transcript};
#[cfg(not(feature = "parallel"))]
use crate::utils::blake3x4::scan_pow_nonce;
#[cfg(feature = "parallel")]
use crate::utils::blake3x4::smallest_pow_nonce;
use crate::utils::blake3x4::{PowTarget, pow_ok};

/// Transcript frame for every Spartan grinding boundary.
const GRINDING_TRANSCRIPT_DOMAIN: &[u8] = b"bitz/spartan/fiat-shamir-grinding/v1";
/// Frame separating the canonical nonce from the seed-derivation inputs.
const GRINDING_NONCE_DOMAIN: &[u8] = b"bitz/spartan/fiat-shamir-grinding/nonce/v1";

/// BLAKE3 outputs 256 bits, so no larger difficulty can be satisfied.
pub const MAX_GRINDING_BITS: u32 = 256;

/// Bench-only Falcon experiment (Aerie-style per-query accounting): every
/// challenge site is ground until its own error is at most `2^-target`,
/// instead of all sites sharing one union budget. The Fiat-Shamir error is
/// then `(Q + R) * 2^-target` for `Q` prover and `R` verifier-only queries.
#[cfg(feature = "bench-internals")]
pub(crate) fn falcon_per_site_grinding() -> bool {
    static MODEL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODEL.get_or_init(|| match std::env::var("BITZ_FALCON_GRINDING_MODEL") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) => match value.as_str() {
            "union" => false,
            "per-site" => true,
            _ => panic!("BITZ_FALCON_GRINDING_MODEL must be union or per-site"),
        },
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("BITZ_FALCON_GRINDING_MODEL must be valid Unicode")
        }
    })
}

#[cfg(not(feature = "bench-internals"))]
pub(crate) fn falcon_per_site_grinding() -> bool {
    false
}

/// Least difficulty with `numerator * 2^-(domain_bits + bits) <= 2^-target`
/// at one challenge site.
pub(crate) fn site_grinding_bits(target: usize, numerator: usize, domain_bits: u32) -> u32 {
    if numerator == 0 {
        return 0;
    }
    (target as u32 + numerator.next_power_of_two().ilog2()).saturating_sub(domain_bits)
}

/// A difficulty with a fractional part stays below this many bits: its
/// threshold is taken on the hash's first 64 bits, and this bound leaves
/// the rounded threshold within `2^-15` of the exact one.
pub const MAX_FRACTIONAL_GRINDING_BITS: u32 = 48;

/// `⌊2^64 · 2^(-1/2^j)⌋` for `j = 1, …, 6`: the square root of one half,
/// its square root, and so on (checked exactly by a test below).
const HALVING_ROOTS: [u64; 6] = [
    0xb504_f333_f9de_6484,
    0xd744_fcca_d69d_6af4,
    0xeac0_c6e7_dd24_392e,
    0xf525_7d15_2486_cc2c,
    0xfa83_b2db_722a_033a,
    0xfd3e_0c0c_f486_c174,
];

/// Marks a fractional difficulty in its transcript encoding.
const FRACTIONAL_WIRE_TAG: u32 = 1 << 31;

/// A proof-of-work difficulty `g`, in steps of 1/64 bit.
///
/// A whole number of bits `k` asks for `k` leading zero bits of the hash:
/// one hash in `2^k` passes. Any other difficulty `g = k + f/64` asks for
/// the hash's first eight bytes, read as a big-endian integer, to be below
/// `T(g) = ⌊⌊2^64 · 2^(-f/64)⌋ / 2^k⌋` ([`Self::threshold`]): a hash passes
/// with probability `T(g)/2^64 <= 2^(-g)`, so the expected work of a search
/// is `2^g` hashes and the difficulty buys `g` bits of security, not the
/// next whole number. `T(g)` is an integer function of `(k, f)`: prover and
/// verifier agree on it on every platform.
///
/// A `u32` converts to the whole-bit difficulty, and a whole-bit difficulty
/// is bound into the transcript by the same four bytes as that `u32`
/// ([`Self::wire`]).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Difficulty {
    /// Steps of 1/64 bit.
    steps: u32,
}

impl Difficulty {
    /// Steps per bit.
    pub const STEPS_PER_BIT: u32 = 64;
    /// No proof of work.
    pub const ZERO: Self = Self { steps: 0 };

    /// `bits` leading zero bits.
    pub const fn from_bits(bits: u32) -> Self {
        Self {
            steps: bits.saturating_mul(Self::STEPS_PER_BIT),
        }
    }

    /// The easiest difficulty worth at least `bits` bits: `bits` rounded up
    /// to the next step, zero when `bits` is not positive.
    pub fn at_least(bits: f64) -> Self {
        if bits <= 0.0 {
            return Self::ZERO;
        }
        // A float-to-integer cast saturates.
        Self {
            steps: (bits * f64::from(Self::STEPS_PER_BIT)).ceil() as u32,
        }
    }

    /// No proof of work is asked for.
    pub const fn is_zero(self) -> bool {
        self.steps == 0
    }

    /// The number of bits when it is whole.
    pub const fn whole_bits(self) -> Option<u32> {
        if self.steps % Self::STEPS_PER_BIT == 0 {
            Some(self.steps / Self::STEPS_PER_BIT)
        } else {
            None
        }
    }

    /// The difficulty rounded up to whole bits.
    pub const fn ceil_bits(self) -> u32 {
        self.steps.div_ceil(Self::STEPS_PER_BIT)
    }

    /// The difficulty in bits.
    pub fn bits(self) -> f64 {
        f64::from(self.steps) / f64::from(Self::STEPS_PER_BIT)
    }

    /// Expected number of hashes of one search, `2^bits`.
    pub fn expected_hashes(self) -> f64 {
        self.bits().exp2()
    }

    /// The four bytes bound into the transcript: the number of bits when it
    /// is whole (what a `u32` difficulty always bound), the tagged step
    /// count otherwise.
    pub const fn wire(self) -> u32 {
        match self.whole_bits() {
            Some(bits) => bits,
            None => FRACTIONAL_WIRE_TAG | self.steps,
        }
    }

    /// `T(g)` of a fractional difficulty below
    /// [`MAX_FRACTIONAL_GRINDING_BITS`]: a hash passes when its first eight
    /// bytes, as a big-endian integer, are below it. Every product rounds
    /// down, so `T(g) <= 2^64 · 2^(-g)`.
    fn threshold(self) -> u64 {
        let (whole, fraction) = (
            self.steps / Self::STEPS_PER_BIT,
            self.steps % Self::STEPS_PER_BIT,
        );
        debug_assert!(fraction != 0 && whole < MAX_FRACTIONAL_GRINDING_BITS);
        // 2^64 · 2^(-fraction/64): bit `5 - j` of the fraction is worth
        // `1/2^(j+1)` of a bit.
        let mut scaled = 1u128 << 64;
        for (j, &root) in HALVING_ROOTS.iter().enumerate() {
            if (fraction >> (5 - j)) & 1 == 1 {
                scaled = (scaled * u128::from(root)) >> 64;
            }
        }
        (scaled >> whole) as u64
    }

    /// The scanner's rule for this difficulty.
    pub(crate) fn target(self) -> PowTarget {
        match self.whole_bits() {
            Some(bits) => PowTarget::LeadingZeros(bits),
            None => PowTarget::AtMost(self.threshold() - 1),
        }
    }
}

impl From<u32> for Difficulty {
    fn from(bits: u32) -> Self {
        Self::from_bits(bits)
    }
}

/// `22` for a whole number of bits, two decimals otherwise (steps of 1/64
/// bit stay distinct).
impl core::fmt::Display for Difficulty {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.whole_bits() {
            Some(bits) => write!(f, "{bits}"),
            None => write!(f, "{:.2}", self.bits()),
        }
    }
}

/// The type-level domain of one class of prover-message grinding boundaries.
///
/// Use a distinct zero-sized marker type for protocol stages whose nonces are
/// not interchangeable.  For example, SHA commitment, Spartan outer-round,
/// and Spartan terminal messages should each implement this trait with a
/// different `DOMAIN` value.
pub trait GrindingDomain {
    /// A non-empty, versioned protocol-stage domain separator.
    const DOMAIN: &'static [u8];
}

#[cfg(feature = "falcon-hybrid")]
macro_rules! grinding_domains {
    ($($name:ident => $domain:literal;)+) => {
        $(
            struct $name;
            impl $crate::piop::spartan::grinding::GrindingDomain for $name {
                const DOMAIN: &'static [u8] = $domain;
            }
        )+
    };
}
#[cfg(feature = "falcon-hybrid")]
pub(crate) use grinding_domains;

/// One indexed grinding boundary in a [`GrindingDomain`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrindingRound<D> {
    index: u64,
    _domain: PhantomData<fn() -> D>,
}

impl<D> GrindingRound<D> {
    /// Constructs the boundary for `index`.
    pub const fn new(index: u64) -> Self {
        Self {
            index,
            _domain: PhantomData,
        }
    }

    /// Returns the canonical round index bound into the transcript.
    pub const fn index(&self) -> u64 {
        self.index
    }
}

/// A 256-bit proof-of-work seed derived from the current transcript.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct GrindingSeed([u8; 32]);

impl GrindingSeed {
    /// Constructs a seed from its canonical bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the canonical seed bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl GenTranscribable for GrindingSeed {
    fn read_transcription_bytes_exact(bytes: &[u8]) -> Self {
        Self(
            bytes
                .try_into()
                .expect("a grinding seed transcript challenge is exactly 32 bytes"),
        )
    }

    fn write_transcription_bytes_exact(&self, buf: &mut [u8]) {
        assert_eq!(buf.len(), Self::NUM_BYTES);
        buf.copy_from_slice(&self.0);
    }
}

impl ConstTranscribable for GrindingSeed {
    const NUM_BYTES: usize = 32;
}

/// Failures while deriving, finding, or checking a grinding nonce.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum GrindingError {
    /// Zero silently disables grinding, while values above 256 cannot be
    /// satisfied by a BLAKE3 digest; a fractional difficulty stays below
    /// [`MAX_FRACTIONAL_GRINDING_BITS`].
    #[error(
        "grinding difficulty must be in 1..={MAX_GRINDING_BITS} bits (below \
         {MAX_FRACTIONAL_GRINDING_BITS} when fractional), got {bits}"
    )]
    InvalidDifficulty { bits: Difficulty },

    /// An empty protocol-stage domain defeats type-level domain separation.
    #[error("grinding domains must be non-empty")]
    EmptyDomain,

    /// No `u64` nonce satisfies the requested seed and difficulty.
    #[error("the u64 grinding nonce space was exhausted")]
    NonceSpaceExhausted,

    /// The supplied nonce does not meet the configured difficulty.
    #[error("grinding nonce {nonce} does not satisfy a {bits}-bit proof of work")]
    InvalidNonce { nonce: u64, bits: Difficulty },
}

/// Binds a typed boundary to `transcript` and squeezes its 256-bit PoW seed.
///
/// Validation happens before the transcript is mutated.  The exact absorbed
/// order is the global frame, type-level domain, round index as `u64` LE, and
/// difficulty as `u32` LE ([`Difficulty::wire`]).
pub fn derive_grinding_seed<D, T>(
    transcript: &mut T,
    round: GrindingRound<D>,
    bits: impl Into<Difficulty>,
) -> Result<GrindingSeed, GrindingError>
where
    D: GrindingDomain,
    T: Transcript,
{
    derive_grinding_seed_in_domain(transcript, D::DOMAIN, round.index, bits)
}

/// [`derive_grinding_seed`] for a domain chosen at runtime: the same bytes
/// as the typed boundary with `D::DOMAIN == domain`.
pub fn derive_grinding_seed_in_domain<T: Transcript>(
    transcript: &mut T,
    domain: &[u8],
    index: u64,
    bits: impl Into<Difficulty>,
) -> Result<GrindingSeed, GrindingError> {
    let bits = bits.into();
    validate_difficulty(bits)?;
    if domain.is_empty() {
        return Err(GrindingError::EmptyDomain);
    }
    transcript.absorb_slice(GRINDING_TRANSCRIPT_DOMAIN);
    transcript.absorb_slice(domain);
    transcript.absorb_slice(&index.to_le_bytes());
    transcript.absorb_slice(&bits.wire().to_le_bytes());
    Ok(transcript.get_challenge())
}

/// [`grind_and_absorb`] for a domain chosen at runtime.
pub fn grind_and_absorb_in_domain<T: Transcript>(
    transcript: &mut T,
    domain: &[u8],
    index: u64,
    bits: impl Into<Difficulty>,
) -> Result<u64, GrindingError> {
    let bits = bits.into();
    let seed = derive_grinding_seed_in_domain(transcript, domain, index, bits)?;
    let nonce = find_grinding_nonce(&seed, bits)?;
    absorb_grinding_nonce(transcript, nonce);
    Ok(nonce)
}

/// [`verify_and_absorb`] for a domain chosen at runtime.
pub fn verify_and_absorb_in_domain<T: Transcript>(
    transcript: &mut T,
    domain: &[u8],
    index: u64,
    bits: impl Into<Difficulty>,
    nonce: u64,
) -> Result<(), GrindingError> {
    let bits = bits.into();
    let seed = derive_grinding_seed_in_domain(transcript, domain, index, bits)?;
    let valid = grinding_nonce_is_valid_unchecked(&seed, nonce, bits);
    absorb_grinding_nonce(transcript, nonce);
    if valid {
        Ok(())
    } else {
        Err(GrindingError::InvalidNonce { nonce, bits })
    }
}

/// Finds the smallest valid nonce and absorbs its canonical encoding.
///
/// With the `parallel` feature, sufficiently expensive searches use ordered
/// parallel searches. The result remains byte-for-byte identical to a serial
/// scan from nonce zero.
pub fn grind_and_absorb<D, T>(
    transcript: &mut T,
    round: GrindingRound<D>,
    bits: impl Into<Difficulty>,
) -> Result<u64, GrindingError>
where
    D: GrindingDomain,
    T: Transcript,
{
    let bits = bits.into();
    let seed = derive_grinding_seed(transcript, round, bits)?;
    let nonce = find_grinding_nonce(&seed, bits)?;
    absorb_grinding_nonce(transcript, nonce);
    Ok(nonce)
}

/// Checks a proof nonce and absorbs its canonical encoding.
///
/// As in the existing Flock challenger bridge, the nonce is absorbed even
/// when it is invalid.  This gives prover and verifier one unambiguous proof
/// item boundary; callers must reject the returned error and must not derive
/// further protocol challenges from a failed verification.
pub fn verify_and_absorb<D, T>(
    transcript: &mut T,
    round: GrindingRound<D>,
    bits: impl Into<Difficulty>,
    nonce: u64,
) -> Result<(), GrindingError>
where
    D: GrindingDomain,
    T: Transcript,
{
    let bits = bits.into();
    let seed = derive_grinding_seed(transcript, round, bits)?;
    let valid = grinding_nonce_is_valid_unchecked(&seed, nonce, bits);
    absorb_grinding_nonce(transcript, nonce);
    if valid {
        Ok(())
    } else {
        Err(GrindingError::InvalidNonce { nonce, bits })
    }
}

/// Finds the smallest `u64` nonce satisfying `bits` for an explicit seed.
///
/// With the `parallel` feature, a search expected to take `2^12` hashes or
/// more is spread over the thread pool; the nonce is the serial scan's.
#[tracing::instrument(skip_all, name = "spartan:grinding", fields(bits = tracing::field::Empty))]
pub fn find_grinding_nonce(
    seed: &GrindingSeed,
    bits: impl Into<Difficulty>,
) -> Result<u64, GrindingError> {
    let bits = bits.into();
    tracing::Span::current().record("bits", tracing::field::display(bits));
    validate_difficulty(bits)?;
    let mut found = Err(GrindingError::NonceSpaceExhausted);
    crate::bitz::clock_grind(crate::bitz::GRIND_PIOP, bits.expected_hashes(), || {
        found = search_grinding_nonce(seed, bits.target());
        found.as_ref().map_or(0, |nonce| *nonce)
    });
    found
}

fn search_grinding_nonce(seed: &GrindingSeed, target: PowTarget) -> Result<u64, GrindingError> {
    #[cfg(feature = "parallel")]
    let found = smallest_pow_nonce(seed.as_bytes(), target);
    #[cfg(not(feature = "parallel"))]
    let found = scan_pow_nonce(seed.as_bytes(), target);
    found.ok_or(GrindingError::NonceSpaceExhausted)
}

/// Checks `nonce` against an explicit seed after validating the difficulty.
pub fn grinding_nonce_is_valid(
    seed: &GrindingSeed,
    nonce: u64,
    bits: impl Into<Difficulty>,
) -> Result<bool, GrindingError> {
    let bits = bits.into();
    validate_difficulty(bits)?;
    Ok(grinding_nonce_is_valid_unchecked(seed, nonce, bits))
}

fn validate_difficulty(bits: Difficulty) -> Result<(), GrindingError> {
    let valid = match bits.whole_bits() {
        Some(whole) => (1..=MAX_GRINDING_BITS).contains(&whole),
        None => bits.ceil_bits() <= MAX_FRACTIONAL_GRINDING_BITS,
    };
    if !valid {
        return Err(GrindingError::InvalidDifficulty { bits });
    }
    Ok(())
}

fn absorb_grinding_nonce(transcript: &mut impl Transcript, nonce: u64) {
    transcript.absorb_slice(GRINDING_NONCE_DOMAIN);
    transcript.absorb_slice(&nonce.to_le_bytes());
}

fn grinding_nonce_is_valid_unchecked(seed: &GrindingSeed, nonce: u64, bits: Difficulty) -> bool {
    pow_ok(seed.as_bytes(), nonce, bits.target())
}

// ---------------------------------------------------------------------
// Per-challenge grinding transcripts (the forest/GKR + ring-switch hooks)
// ---------------------------------------------------------------------

/// The forest/opening grinding domain: every challenge drawn inside the
/// exponent-fold opening region (forest sumcheck rounds, claim
/// unifications, the ring-switch/batching draws) is preceded by one typed
/// boundary in this domain when the security profile sets a nonzero
/// difficulty. Paper §Instantiation: each GKR round carries `3/|K|`
/// (~2^-126.4), so λ = 128 takes two bits per round; the ring-switch
/// round's `1/|K|` takes one — a uniform per-draw difficulty of
/// `max(2, 1)` covers both.
pub enum ForestRoundGrinding {}

impl GrindingDomain for ForestRoundGrinding {
    const DOMAIN: &'static [u8] = b"bitz/forest/round-grinding/v1";
}

/// Prover-side transcript adapter: before every challenge drawn through
/// it, grinds one boundary in the domain `D` (default
/// [`ForestRoundGrinding`]) at the configured difficulty and records the
/// nonce. At difficulty 0 it is a transparent pass-through — not one
/// transcript byte moves.
///
/// Wrap exactly the region whose rounds the difficulty covers and call
/// [`Self::finish`] to recover the nonces for the proof; leave any inner
/// Ligerito call OUTSIDE the wrapper (flock carries its own grinding
/// configuration).
pub struct ProverGrindingTranscript<'a, T, D = ForestRoundGrinding> {
    inner: &'a mut T,
    bits: u32,
    domain: &'static [u8],
    next_index: u64,
    nonces: Vec<u64>,
    _domain: PhantomData<fn() -> D>,
}

impl<'a, T: Transcript, D: GrindingDomain> ProverGrindingTranscript<'a, T, D> {
    /// Wraps `inner` at `bits` difficulty per drawn challenge.
    pub fn new(inner: &'a mut T, bits: u32) -> Self {
        Self::new_in_domain(inner, bits, D::DOMAIN)
    }
}

impl<'a, T: Transcript, D> ProverGrindingTranscript<'a, T, D> {
    /// Wraps `inner` at `bits` difficulty per drawn challenge, grinding in
    /// a domain chosen at runtime (the type parameter is then nominal).
    pub fn new_in_domain(inner: &'a mut T, bits: u32, domain: &'static [u8]) -> Self {
        Self {
            inner,
            bits,
            domain,
            next_index: 0,
            nonces: Vec::new(),
            _domain: PhantomData,
        }
    }

    /// The nonces ground so far, in draw order (empty at difficulty 0).
    pub fn finish(self) -> Vec<u64> {
        self.nonces
    }
}

impl<T: Transcript, D> Transcript for ProverGrindingTranscript<'_, T, D> {
    fn fill_sampling_bytes(&mut self, output: &mut [u8]) {
        self.inner.fill_sampling_bytes(output);
    }

    fn begin_sampling(&mut self) {
        if self.bits > 0 {
            let index = self.next_index;
            self.next_index = self.next_index.wrapping_add(1);
            let nonce = grind_and_absorb_in_domain(self.inner, self.domain, index, self.bits)
                .expect("per-round grinding difficulty is validated by the profile");
            self.nonces.push(nonce);
        }
        self.inner.begin_sampling();
    }

    fn get_challenge<C: ConstTranscribable>(&mut self) -> C {
        if self.bits > 0 {
            let index = self.next_index;
            self.next_index = self.next_index.wrapping_add(1);
            let nonce = grind_and_absorb_in_domain(self.inner, self.domain, index, self.bits)
                .expect("per-round grinding difficulty is validated by the profile");
            self.nonces.push(nonce);
        }
        self.inner.get_challenge()
    }

    fn absorb_inner(&mut self, v: &[u8]) {
        self.inner.absorb_inner(v);
    }
}

/// Verifier-side twin of [`ProverGrindingTranscript`]: before every drawn
/// challenge it checks (and absorbs) the next proof nonce at the same
/// difficulty. Nonce failures and count mismatches are deferred to
/// [`Self::finish`] so the transcript stays deterministic — the caller
/// MUST propagate that result before accepting the proof.
pub struct VerifierGrindingTranscript<'a, 'n, T, D = ForestRoundGrinding> {
    inner: &'a mut T,
    bits: u32,
    domain: &'static [u8],
    next_index: u64,
    nonces: &'n [u64],
    consumed: usize,
    failure: Option<GrindingError>,
    _domain: PhantomData<fn() -> D>,
}

impl<'a, 'n, T: Transcript, D: GrindingDomain> VerifierGrindingTranscript<'a, 'n, T, D> {
    /// Wraps `inner`, checking `nonces` at `bits` difficulty per draw.
    pub fn new(inner: &'a mut T, bits: u32, nonces: &'n [u64]) -> Self {
        Self::new_in_domain(inner, bits, nonces, D::DOMAIN)
    }
}

impl<'a, 'n, T: Transcript, D> VerifierGrindingTranscript<'a, 'n, T, D> {
    /// Wraps `inner`, checking `nonces` at `bits` difficulty per draw in a
    /// domain chosen at runtime.
    pub fn new_in_domain(
        inner: &'a mut T,
        bits: u32,
        nonces: &'n [u64],
        domain: &'static [u8],
    ) -> Self {
        Self {
            inner,
            bits,
            domain,
            next_index: 0,
            nonces,
            consumed: 0,
            failure: None,
            _domain: PhantomData,
        }
    }

    /// Succeeds iff every drawn challenge consumed one valid nonce and no
    /// nonce is left over.
    #[must_use = "an unverified grinding region proves nothing"]
    pub fn finish(self) -> Result<(), GrindingError> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if self.consumed != self.nonces.len() {
            return Err(GrindingError::InvalidNonce {
                nonce: self.nonces.get(self.consumed).copied().unwrap_or(0),
                bits: self.bits.into(),
            });
        }
        Ok(())
    }
}

impl<T: Transcript, D> Transcript for VerifierGrindingTranscript<'_, '_, T, D> {
    fn fill_sampling_bytes(&mut self, output: &mut [u8]) {
        self.inner.fill_sampling_bytes(output);
    }

    fn begin_sampling(&mut self) {
        if self.bits > 0 {
            let index = self.next_index;
            self.next_index = self.next_index.wrapping_add(1);
            // A missing nonce absorbs a canonical zero so the transcript
            // stays deterministic; `finish` reports the failure.
            let nonce = self.nonces.get(self.consumed).copied().unwrap_or(0);
            self.consumed = self.consumed.saturating_add(1);
            if let Err(error) =
                verify_and_absorb_in_domain(self.inner, self.domain, index, self.bits, nonce)
            {
                self.failure.get_or_insert(error);
            }
        }
        self.inner.begin_sampling();
    }

    fn get_challenge<C: ConstTranscribable>(&mut self) -> C {
        if self.bits > 0 {
            let index = self.next_index;
            self.next_index = self.next_index.wrapping_add(1);
            // A missing nonce absorbs a canonical zero so the transcript
            // stays deterministic; `finish` reports the failure.
            let nonce = self.nonces.get(self.consumed).copied().unwrap_or(0);
            self.consumed = self.consumed.saturating_add(1);
            if let Err(error) =
                verify_and_absorb_in_domain(self.inner, self.domain, index, self.bits, nonce)
            {
                self.failure.get_or_insert(error);
            }
        }
        self.inner.get_challenge()
    }

    fn absorb_inner(&mut self, v: &[u8]) {
        self.inner.absorb_inner(v);
    }
}

#[cfg(test)]
mod tests {
    use crate::transcript::{Blake3Transcript, traits::Transcript};

    use super::*;

    enum InitialMessage {}
    enum OuterRound {}
    enum Empty {}

    impl GrindingDomain for InitialMessage {
        const DOMAIN: &'static [u8] = b"test/spartan-grinding/initial/v1";
    }

    impl GrindingDomain for OuterRound {
        const DOMAIN: &'static [u8] = b"test/spartan-grinding/outer-round/v1";
    }

    impl GrindingDomain for Empty {
        const DOMAIN: &'static [u8] = b"";
    }

    fn transcript() -> Blake3Transcript {
        let mut transcript = Blake3Transcript::new();
        transcript.absorb_slice(b"fixed public statement");
        transcript.absorb_slice(b"fixed prover message");
        transcript
    }

    #[test]
    fn internal_sampler_reads_do_not_create_grinding_rounds() {
        let mut prover = transcript();
        let mut verifier = transcript();
        let mut p = ProverGrindingTranscript::<_, OuterRound>::new(&mut prover, 1);
        let prime = crate::prime_sampling::sample_prime_context(&mut p, 251, 251, 128).unwrap();
        let p_next: u64 = p.get_challenge();
        let nonces = p.finish();
        assert_eq!(
            nonces.len(),
            1,
            "only the explicit following challenge is ground"
        );
        let mut v = VerifierGrindingTranscript::<_, OuterRound>::new(&mut verifier, 1, &nonces);
        let replay = crate::prime_sampling::sample_prime_context(&mut v, 251, 251, 128).unwrap();
        assert_eq!(prime.modulus(), replay.modulus());
        assert_eq!(p_next, v.get_challenge::<u64>());
        v.finish().unwrap();
        assert_eq!(
            prover.get_challenge::<u64>(),
            verifier.get_challenge::<u64>()
        );
    }

    #[test]
    fn prover_and_verifier_are_deterministic_and_continue_in_lockstep() {
        let mut prover = transcript();
        let mut verifier = transcript();

        let nonce =
            grind_and_absorb(&mut prover, GrindingRound::<InitialMessage>::new(0), 9).unwrap();
        verify_and_absorb(
            &mut verifier,
            GrindingRound::<InitialMessage>::new(0),
            9,
            nonce,
        )
        .unwrap();

        assert_eq!(
            prover.get_challenge::<u128>(),
            verifier.get_challenge::<u128>()
        );

        let mut repeated = transcript();
        assert_eq!(
            grind_and_absorb(&mut repeated, GrindingRound::<InitialMessage>::new(0), 9,).unwrap(),
            nonce
        );
    }

    #[test]
    fn invalid_nonce_is_rejected_and_still_absorbed_canonically() {
        const BITS: u32 = 8;
        let mut prover = transcript();
        let valid =
            grind_and_absorb(&mut prover, GrindingRound::<InitialMessage>::new(0), BITS).unwrap();

        let mut seed_transcript = transcript();
        let seed = derive_grinding_seed(
            &mut seed_transcript,
            GrindingRound::<InitialMessage>::new(0),
            BITS,
        )
        .unwrap();
        let invalid = (0..=u64::MAX)
            .find(|&nonce| nonce != valid && !grinding_nonce_is_valid(&seed, nonce, BITS).unwrap())
            .unwrap();

        let mut verifier = transcript();
        assert_eq!(
            verify_and_absorb(
                &mut verifier,
                GrindingRound::<InitialMessage>::new(0),
                BITS,
                invalid,
            ),
            Err(GrindingError::InvalidNonce {
                nonce: invalid,
                bits: BITS.into(),
            })
        );

        // Reproduce the documented framing explicitly. This pins both the
        // nonce's byte order and the fact that invalid nonces are absorbed.
        seed_transcript.absorb_slice(GRINDING_NONCE_DOMAIN);
        seed_transcript.absorb_slice(&invalid.to_le_bytes());
        assert_eq!(
            verifier.get_challenge::<u128>(),
            seed_transcript.get_challenge::<u128>()
        );
    }

    #[test]
    fn domain_round_and_difficulty_separate_seeds() {
        let initial = derive_grinding_seed(
            &mut transcript(),
            GrindingRound::<InitialMessage>::new(0),
            8,
        )
        .unwrap();
        let other_domain =
            derive_grinding_seed(&mut transcript(), GrindingRound::<OuterRound>::new(0), 8)
                .unwrap();
        let other_round = derive_grinding_seed(
            &mut transcript(),
            GrindingRound::<InitialMessage>::new(1),
            8,
        )
        .unwrap();
        let other_difficulty = derive_grinding_seed(
            &mut transcript(),
            GrindingRound::<InitialMessage>::new(0),
            9,
        )
        .unwrap();

        assert_ne!(initial, other_domain);
        assert_ne!(initial, other_round);
        assert_ne!(initial, other_difficulty);
    }

    #[test]
    fn invalid_boundary_configuration_does_not_mutate_transcript() {
        for bits in [0, MAX_GRINDING_BITS + 1] {
            let mut actual = transcript();
            let mut untouched = actual.clone();
            assert_eq!(
                derive_grinding_seed(&mut actual, GrindingRound::<InitialMessage>::new(0), bits,),
                Err(GrindingError::InvalidDifficulty { bits: bits.into() })
            );
            assert_eq!(
                actual.get_challenge::<u128>(),
                untouched.get_challenge::<u128>()
            );
        }

        let mut actual = transcript();
        let mut untouched = actual.clone();
        assert_eq!(
            derive_grinding_seed(&mut actual, GrindingRound::<Empty>::new(0), 1),
            Err(GrindingError::EmptyDomain)
        );
        assert_eq!(
            actual.get_challenge::<u128>(),
            untouched.get_challenge::<u128>()
        );
    }

    #[test]
    fn grinding_transcripts_stay_in_lockstep_and_gate_the_nonces() {
        const BITS: u32 = 6;
        let mut prover_inner = transcript();
        let mut prover: ProverGrindingTranscript<_, ForestRoundGrinding> =
            ProverGrindingTranscript::new(&mut prover_inner, BITS);
        let a: u128 = prover.get_challenge();
        prover.absorb_slice(b"round message");
        let b: u128 = prover.get_challenge();
        let nonces = prover.finish();
        assert_eq!(nonces.len(), 2);

        let mut verifier_inner = transcript();
        let mut verifier: VerifierGrindingTranscript<_, ForestRoundGrinding> =
            VerifierGrindingTranscript::new(&mut verifier_inner, BITS, &nonces);
        let va: u128 = verifier.get_challenge();
        verifier.absorb_slice(b"round message");
        let vb: u128 = verifier.get_challenge();
        verifier.finish().unwrap();
        assert_eq!((a, b), (va, vb));

        // A tampered nonce is caught at finish.
        let mut bad = nonces.clone();
        bad[1] ^= 1;
        let mut verifier_inner = transcript();
        let mut verifier: VerifierGrindingTranscript<_, ForestRoundGrinding> =
            VerifierGrindingTranscript::new(&mut verifier_inner, BITS, &bad);
        let _: u128 = verifier.get_challenge();
        verifier.absorb_slice(b"round message");
        let _: u128 = verifier.get_challenge();
        assert!(verifier.finish().is_err());

        // Leftover nonces are caught at finish.
        let mut verifier_inner = transcript();
        let mut verifier: VerifierGrindingTranscript<_, ForestRoundGrinding> =
            VerifierGrindingTranscript::new(&mut verifier_inner, BITS, &nonces);
        let _: u128 = verifier.get_challenge();
        assert!(verifier.finish().is_err());
    }

    #[test]
    fn zero_difficulty_grinding_transcript_is_a_transparent_passthrough() {
        let mut wrapped_inner = transcript();
        let mut wrapped: ProverGrindingTranscript<_, ForestRoundGrinding> =
            ProverGrindingTranscript::new(&mut wrapped_inner, 0);
        wrapped.absorb_slice(b"message");
        let a: u128 = wrapped.get_challenge();
        assert!(wrapped.finish().is_empty());

        let mut plain = transcript();
        plain.absorb_slice(b"message");
        let b: u128 = plain.get_challenge();
        assert_eq!(a, b);

        let mut verifier_inner = transcript();
        let mut verifier: VerifierGrindingTranscript<_, ForestRoundGrinding> =
            VerifierGrindingTranscript::new(&mut verifier_inner, 0, &[]);
        verifier.absorb_slice(b"message");
        let c: u128 = verifier.get_challenge();
        verifier.finish().unwrap();
        assert_eq!(a, c);
    }

    /// The search returns the serial scan's nonce on both sides of the
    /// point where it takes the thread pool, for both rules.
    #[test]
    fn search_returns_the_serial_minimum() {
        let seed = GrindingSeed::from_bytes([0x5a; 32]);
        for bits in [
            Difficulty::from_bits(11),
            Difficulty::from_bits(13),
            Difficulty::at_least(10.4),
            Difficulty::at_least(13.7),
        ] {
            let serial = (0..u64::MAX)
                .find(|&nonce| grinding_nonce_is_valid(&seed, nonce, bits).unwrap())
                .unwrap();
            assert_eq!(find_grinding_nonce(&seed, bits).unwrap(), serial, "{bits}");
        }
    }

    /// `HALVING_ROOTS[j - 1]` is `⌊2^64 · 2^(-1/2^j)⌋`: its `2^j`-th power is
    /// at most `2^(64·2^j - 1)`, and the next integer's exceeds it. Checked
    /// in exact arithmetic.
    #[test]
    fn halving_roots_are_exact() {
        use num_bigint::BigUint;
        for (index, &root) in HALVING_ROOTS.iter().enumerate() {
            let j = index as u32 + 1;
            let bound = BigUint::from(1u8) << (64 * (1usize << j) - 1);
            assert!(BigUint::from(root).pow(1 << j) <= bound, "j = {j}");
            assert!(BigUint::from(root + 1).pow(1 << j) > bound, "j = {j}");
        }
    }

    /// Whole bits keep the leading-zeros rule and the bytes a `u32` bound;
    /// a fractional difficulty rounds up to the next step and tags its
    /// encoding.
    #[test]
    fn difficulties_round_up_and_encode_whole_bits_as_before() {
        for bits in [0u32, 1, 9, 22, 28, 256] {
            let difficulty = Difficulty::from(bits);
            assert_eq!(difficulty.whole_bits(), Some(bits));
            assert_eq!(difficulty.ceil_bits(), bits);
            assert_eq!(difficulty.wire(), bits);
            assert_eq!(difficulty.target(), PowTarget::LeadingZeros(bits));
            assert_eq!(Difficulty::at_least(f64::from(bits)), difficulty);
            assert_eq!(difficulty.to_string(), bits.to_string());
        }
        assert_eq!(Difficulty::at_least(-3.0), Difficulty::ZERO);
        assert_eq!(Difficulty::at_least(f64::NEG_INFINITY), Difficulty::ZERO);
        let fractional = Difficulty::at_least(21.3051);
        assert_eq!(fractional.whole_bits(), None);
        assert_eq!(fractional.ceil_bits(), 22);
        // 21 + 20/64 = 21.3125 is the first step at or above 21.3051.
        assert_eq!(fractional.bits(), 21.3125);
        assert_eq!(fractional.wire(), (1 << 31) | (21 * 64 + 20));
        assert_eq!(fractional.to_string(), "21.31");
        assert!(Difficulty::from_bits(21) < fractional && fractional < Difficulty::from_bits(22));
        // One step below a whole number of bits is still fractional; past
        // it the next whole number is asked for.
        assert_eq!(Difficulty::at_least(21.98).bits(), 21.0 + 63.0 / 64.0);
        assert_eq!(Difficulty::at_least(21.99), Difficulty::from_bits(22));
        assert_eq!(Difficulty::at_least(21.0 + 1e-9).bits(), 21.0 + 1.0 / 64.0);
    }

    /// The number `T` of passing values of the first eight bytes is at most
    /// `2^64 · 2^(-g)` at every step (a hash passes with probability at
    /// most `2^(-g)`), within one part in `2^14` of it, and decreasing in
    /// `g`. In exact arithmetic on the 64-th powers: with `g = steps/64`,
    /// `T^64 · 2^steps <= 2^(64·64)`.
    #[test]
    fn thresholds_never_exceed_the_exact_value() {
        use num_bigint::BigUint;
        let one = BigUint::from(1u8);
        let mut previous = 1u128 << 64;
        for steps in 1..MAX_FRACTIONAL_GRINDING_BITS * Difficulty::STEPS_PER_BIT {
            let difficulty = Difficulty { steps };
            let passing = match difficulty.target() {
                PowTarget::AtMost(max) => u128::from(max) + 1,
                PowTarget::LeadingZeros(bits) => 1u128 << (64 - bits),
            };
            let exact_power = &one << (64 * 64 - steps as usize);
            let passing_exact = BigUint::from(passing);
            assert!(passing_exact.pow(64) <= exact_power, "{difficulty}");
            // (T (1 + 2^-14))^64 exceeds the exact power.
            let slack = (&passing_exact << 14usize) + &passing_exact;
            assert!(
                slack.pow(64) > (exact_power << (14 * 64usize)),
                "{difficulty}"
            );
            assert!(passing < previous, "{difficulty}: thresholds must decrease");
            previous = passing;
        }
    }

    /// A fractional boundary: prover and verifier agree, the nonce is the
    /// smallest one under the threshold, a nonce above the threshold is
    /// rejected, and the same boundary at the neighbouring whole numbers of
    /// bits derives other seeds.
    #[test]
    fn fractional_boundaries_roundtrip_and_reject_bad_nonces() {
        let bits = Difficulty::at_least(9.37);
        let mut prover = transcript();
        let nonce =
            grind_and_absorb(&mut prover, GrindingRound::<InitialMessage>::new(0), bits).unwrap();
        let mut verifier = transcript();
        verify_and_absorb(
            &mut verifier,
            GrindingRound::<InitialMessage>::new(0),
            bits,
            nonce,
        )
        .unwrap();
        assert_eq!(
            prover.get_challenge::<u128>(),
            verifier.get_challenge::<u128>()
        );

        let seed = derive_grinding_seed(
            &mut transcript(),
            GrindingRound::<InitialMessage>::new(0),
            bits,
        )
        .unwrap();
        let PowTarget::AtMost(max) = bits.target() else {
            panic!("a fractional difficulty checks a threshold")
        };
        let first_eight = |nonce: u64| {
            let mut message = seed.as_bytes().to_vec();
            message.extend_from_slice(&nonce.to_le_bytes());
            u64::from_be_bytes(blake3::hash(&message).as_bytes()[..8].try_into().unwrap())
        };
        assert_eq!((0..=nonce).find(|&n| first_eight(n) <= max), Some(nonce));
        let invalid = (0..u64::MAX).find(|&n| first_eight(n) > max).unwrap();
        assert_eq!(
            verify_and_absorb(
                &mut transcript(),
                GrindingRound::<InitialMessage>::new(0),
                bits,
                invalid,
            ),
            Err(GrindingError::InvalidNonce {
                nonce: invalid,
                bits,
            })
        );
        for whole in [9u32, 10] {
            let other = derive_grinding_seed(
                &mut transcript(),
                GrindingRound::<InitialMessage>::new(0),
                whole,
            )
            .unwrap();
            assert_ne!(seed, other);
        }
    }

    /// Out-of-range difficulties are rejected before the transcript moves.
    #[test]
    fn oversized_fractional_difficulties_are_rejected() {
        let seed = GrindingSeed::from_bytes([7; 32]);
        let largest = Difficulty {
            steps: MAX_FRACTIONAL_GRINDING_BITS * Difficulty::STEPS_PER_BIT - 1,
        };
        assert!(grinding_nonce_is_valid(&seed, 0, largest).is_ok());
        for bits in [
            Difficulty {
                steps: MAX_FRACTIONAL_GRINDING_BITS * Difficulty::STEPS_PER_BIT + 1,
            },
            Difficulty::at_least(1e30),
        ] {
            assert_eq!(
                grinding_nonce_is_valid(&seed, 0, bits),
                Err(GrindingError::InvalidDifficulty { bits })
            );
            let mut actual = transcript();
            let mut untouched = actual.clone();
            assert!(
                derive_grinding_seed(&mut actual, GrindingRound::<InitialMessage>::new(0), bits)
                    .is_err()
            );
            assert_eq!(
                actual.get_challenge::<u128>(),
                untouched.get_challenge::<u128>()
            );
        }
    }
}

#[cfg(test)]
mod sampling_boundary_tests {
    use super::*;
    use crate::transcript::{Blake3Transcript, traits::ConstTranscribable};

    struct RetryingTranscript {
        inner: Blake3Transcript,
        word_reads: usize,
    }
    impl RetryingTranscript {
        fn new() -> Self {
            Self {
                inner: Blake3Transcript::new(),
                word_reads: 0,
            }
        }
    }
    impl Transcript for RetryingTranscript {
        fn get_challenge<C: ConstTranscribable>(&mut self) -> C {
            self.inner.get_challenge()
        }
        fn fill_sampling_bytes(&mut self, out: &mut [u8]) {
            self.inner.fill_sampling_bytes(out);
            self.word_reads += 1;
            out.fill(if self.word_reads <= 2 { 255 } else { 0 });
            if self.word_reads == 3 {
                out[0] = 42;
            }
        }
        fn absorb_inner(&mut self, value: &[u8]) {
            self.inner.absorb_inner(value);
        }
    }
    enum SamplingRound {}
    impl GrindingDomain for SamplingRound {
        const DOMAIN: &'static [u8] = b"test/field-sampling";
    }

    #[test]
    fn field_sampling_retries_share_one_grinding_boundary_and_replay() {
        let field = field::FpCtx::from_prime_u128((1u128 << 127) - 1);
        let mut prover = RetryingTranscript::new();
        let mut grinded = ProverGrindingTranscript::<_, SamplingRound>::new(&mut prover, 4);
        let value =
            crate::piop::spartan::squeeze_field::<field::Fp<2>, _>(&mut grinded, &field).unwrap();
        let nonces = grinded.finish();
        assert_eq!(nonces.len(), 1);
        assert_eq!(prover.word_reads, 4);
        assert_eq!(u128::from(field.to_integer(&value)), 42);
        let mut verifier = RetryingTranscript::new();
        let mut grinded =
            VerifierGrindingTranscript::<_, SamplingRound>::new(&mut verifier, 4, &nonces);
        let replay =
            crate::piop::spartan::squeeze_field::<field::Fp<2>, _>(&mut grinded, &field).unwrap();
        grinded.finish().unwrap();
        assert_eq!(value, replay);
        assert_eq!(verifier.word_reads, 4);
        assert_eq!(prover.inner.state_digest(), verifier.inner.state_digest());
    }
}
