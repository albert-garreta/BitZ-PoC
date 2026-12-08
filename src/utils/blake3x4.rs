//! Batched BLAKE3 single-block compression for proof-of-work nonce scans.
//!
//! Every BitZ grind tests `blake3(prefix ‖ nonce_le)` for consecutive nonces
//! — the Ligerito challenger's 16-byte seed, the Spartan/forest/Round-0
//! boundaries' 32-byte seed — one message of at most 64 bytes per attempt,
//! so one compression each. The `blake3` crate runs single compressions
//! through its portable scalar kernel on aarch64 (its NEON code is the
//! multi-chunk `hash_many` path), which made the level-0 fold grinding of a
//! Johnson-regime opener (2^21–2^23 attempts at the hybrid shapes) the
//! largest part of its Ligerito time. [`first_pow_nonce`] compresses sixteen
//! nonces at once in NEON or AVX-512 lanes (eight in AVX2 lanes) and returns
//! exactly the nonce a serial scan would: the SMALLEST hit of the range. Every kernel
//! constant is the BLAKE3 specification's (the equivalence tests below pin
//! the lanes to `blake3::hash` bit for bit). The NEON kernel does not redo
//! per nonce what the prefix alone fixes (most of round 1) and stops round 7
//! at the first output word, the only one a scan reads.
//!
//! A hash is a hit under one of two rules ([`PowTarget`]): at least `k`
//! leading zero bits (one hash in `2^k`), or its first eight bytes at most
//! a threshold (any work between two powers of two). A `u32` is the first.

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const MSG_SCHEDULE: [[usize; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];
/// One message of at most 64 bytes: one block of one chunk, hashed as
/// the root.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const FLAGS: u32 = 1 | 2 | 8; // CHUNK_START | CHUNK_END | ROOT

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "x86_64")]
mod avx512;

/// Longest prefix (bytes) that keeps `prefix ‖ nonce` inside one block.
pub(crate) const MAX_PREFIX_LEN: usize = 56;

/// What `blake3(prefix ‖ nonce_le)` must satisfy to be a valid proof of work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PowTarget {
    /// At least this many leading zero bits: one hash in `2^bits`.
    LeadingZeros(u32),
    /// The first eight bytes, read as a big-endian integer, are at most
    /// this value: `max + 1` hashes in `2^64`, so the expected work need not
    /// be a power of two. `LeadingZeros(k)` with `k <= 64` accepts exactly
    /// the hashes of `AtMost((2^64 >> k) - 1)`.
    AtMost(u64),
}

impl From<u32> for PowTarget {
    fn from(bits: u32) -> Self {
        Self::LeadingZeros(bits)
    }
}

/// Below `2^POOL_MIN_BITS` expected hashes a search runs on the calling
/// thread: waking the pool costs more than the scan.
#[cfg(feature = "parallel")]
const POOL_MIN_BITS: u32 = 12;

impl PowTarget {
    /// Whether a digest meets the target.
    pub(crate) fn admits(self, hash: &[u8; 32]) -> bool {
        match self {
            Self::LeadingZeros(bits) => leading_zero_bits(hash) >= bits,
            Self::AtMost(max) => {
                u64::from_be_bytes(hash[..8].try_into().expect("eight bytes")) <= max
            }
        }
    }

    /// Fewer than `2^POOL_MIN_BITS` expected hashes.
    #[cfg(feature = "parallel")]
    fn is_light(self) -> bool {
        match self {
            Self::LeadingZeros(bits) => bits < POOL_MIN_BITS,
            Self::AtMost(max) => max >> (64 - POOL_MIN_BITS) != 0,
        }
    }

    /// At most `2^16` expected hashes.
    #[cfg(all(feature = "parallel", target_arch = "x86_64"))]
    fn is_short(self) -> bool {
        match self {
            Self::LeadingZeros(bits) => bits <= 16,
            Self::AtMost(max) => max >= u64::MAX >> 16,
        }
    }

    /// What the first hash word settles for this target.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn lanes(self) -> Lanes {
        // The largest admitted value of the first eight bytes.
        let max = match self {
            Self::LeadingZeros(bits) => u64::MAX.checked_shr(bits).unwrap_or(0),
            Self::AtMost(max) => max,
        };
        let last = (max >> 32) as u32;
        Lanes {
            last,
            sure: u64::from(last) + u64::from(max as u32 == u32::MAX),
        }
    }
}

/// What a lane's first hash word settles. With `w` the hash's first four
/// bytes read as a big-endian integer: `w > last` misses the target,
/// `w < sure` meets it, and `w == last >= sure` needs the whole hash.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy)]
struct Lanes {
    last: u32,
    sure: u64,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl Lanes {
    /// `word` is the first output word as the kernel leaves it (the hash's
    /// bytes 0..4 little-endian); the whole hash is recomputed only for the
    /// one first word that does not settle the target.
    #[inline(always)]
    fn admits(self, word: u32, prefix: &[u8], nonce: u64, target: PowTarget) -> bool {
        let w = word.swap_bytes();
        w <= self.last && (u64::from(w) < self.sure || pow_ok(prefix, nonce, target))
    }
}

/// `blake3(prefix ‖ nonce_le)` meets `target` (a `u32`: at least that many
/// leading zero bits).
pub(crate) fn pow_ok(prefix: &[u8], nonce: u64, target: impl Into<PowTarget>) -> bool {
    assert!(
        prefix.len() <= MAX_PREFIX_LEN,
        "proof-of-work prefix exceeds one block"
    );
    let mut buf = [0u8; 64];
    buf[..prefix.len()].copy_from_slice(prefix);
    buf[prefix.len()..prefix.len() + 8].copy_from_slice(&nonce.to_le_bytes());
    let hash = blake3::hash(&buf[..prefix.len() + 8]);
    target.into().admits(hash.as_bytes())
}

pub(crate) fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let mut acc = 0u32;
    for &b in bytes {
        if b == 0 {
            acc = acc.wrapping_add(8);
        } else {
            return acc.wrapping_add(b.leading_zeros());
        }
    }
    acc
}

/// The smallest nonce in `start..end` whose `blake3(prefix ‖ nonce_le)`
/// meets `target`, scanning in increasing order.
/// `prefix` is at most [`MAX_PREFIX_LEN`] bytes; the NEON lanes take a
/// prefix of whole 32-bit words (every BitZ seed), as do the x86 SIMD lanes; other inputs scan
/// through the reference hash.
pub(crate) fn first_pow_nonce(
    prefix: &[u8],
    start: u64,
    end: u64,
    target: impl Into<PowTarget>,
) -> Option<u64> {
    assert!(
        prefix.len() <= MAX_PREFIX_LEN,
        "proof-of-work prefix exceeds one block"
    );
    let target = target.into();
    #[cfg(target_arch = "aarch64")]
    if prefix.len() % 4 == 0 {
        // SAFETY: NEON is a baseline feature of every aarch64 target.
        return unsafe { neon::first_pow_nonce(prefix, start, end, target) };
    }
    #[cfg(target_arch = "x86_64")]
    if prefix.len() % 4 == 0 {
        if std::is_x86_feature_detected!("avx512f") {
            // SAFETY: AVX512F support was checked above; the public prefix
            // bound is asserted at entry and the kernel accepts whole words.
            return unsafe { avx512::first_pow_nonce(prefix, start, end, target) };
        }
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was checked above, with the same bounds.
            return unsafe { avx2::first_pow_nonce(prefix, start, end, target) };
        }
    }
    (start..end).find(|&n| pow_ok(prefix, n, target))
}

/// The smallest nonce of the whole `u64` space meeting `target`, scanned on
/// the calling thread.
pub(crate) fn scan_pow_nonce(prefix: &[u8], target: impl Into<PowTarget>) -> Option<u64> {
    let target = target.into();
    first_pow_nonce(prefix, 0, u64::MAX, target)
        .or_else(|| pow_ok(prefix, u64::MAX, target).then_some(u64::MAX))
}

/// The smallest nonce whose `blake3(prefix ‖ nonce_le)` meets `target`,
/// scanned by every thread of the pool: threads take
/// consecutive chunks of the nonce space from a shared counter and keep the
/// running minimum hit; a thread stops once its next chunk starts at or
/// above that minimum. Every chunk below the smallest hit's chunk is taken
/// (the counter is monotonic) and scanned to completion, each chunk yields
/// its own smallest hit, so the result is exactly the serial scan's nonce
/// whatever the scheduling — a single thread running every task included.
/// Unlike a wave-synchronised search, no chunk beyond the hit's is scanned
/// except those already in flight. A search expected to end within
/// `2^POOL_MIN_BITS` hashes is that serial scan itself ([`scan_pow_nonce`]),
/// with the same nonce. `None` once the `u64` nonce space is
/// exhausted (a theoretical bound only).
#[cfg(feature = "parallel")]
pub(crate) fn smallest_pow_nonce(prefix: &[u8], target: impl Into<PowTarget>) -> Option<u64> {
    let target = target.into();
    if target.is_light() {
        return scan_pow_nonce(prefix, target);
    }
    // Short AVX-512 searches benefit from smaller chunks: workers finish
    // in-flight scans sooner after another worker finds the minimum. Keep
    // larger chunks for long searches to amortize shared-counter traffic.
    #[cfg(target_arch = "x86_64")]
    if target.is_short() && prefix.len() % 4 == 0 && std::is_x86_feature_detected!("avx512f") {
        return smallest_pow_nonce_with::<8>(prefix, target);
    }
    smallest_pow_nonce_with::<10>(prefix, target)
}

/// [`smallest_pow_nonce`]'s pool search with chunks of `2^CHUNK_LOG` nonces.
#[cfg(feature = "parallel")]
fn smallest_pow_nonce_with<const CHUNK_LOG: u32>(prefix: &[u8], target: PowTarget) -> Option<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};
    assert!((1..64).contains(&CHUNK_LOG));
    let next = AtomicU64::new(0);
    let best = AtomicU64::new(u64::MAX);
    rayon::broadcast(|_| {
        loop {
            let chunk = next.fetch_add(1, Ordering::Relaxed);
            if chunk >= 1 << (64 - CHUNK_LOG) {
                break;
            }
            let start = chunk << CHUNK_LOG;
            if start >= best.load(Ordering::Relaxed) {
                break;
            }
            if let Some(n) =
                first_pow_nonce(prefix, start, start.saturating_add(1 << CHUNK_LOG), target)
            {
                best.fetch_min(n, Ordering::Relaxed);
            }
        }
    });
    let found = best.load(Ordering::Relaxed);
    // The last nonce of the space is excluded by the half-open chunks.
    if found == u64::MAX && !pow_ok(prefix, u64::MAX, target) {
        return None;
    }
    Some(found)
}

#[cfg(target_arch = "aarch64")]
mod neon {
    // Every `unsafe` operation below is a NEON intrinsic, sound on any
    // aarch64 target (NEON is a baseline feature there), or a load or store
    // through a local array of exactly the vector's width.
    #![allow(unsafe_op_in_unsafe_fn)]

    use core::arch::aarch64::*;

    use super::{FLAGS, IV, MSG_SCHEDULE};

    /// Byte shuffle rotating every 32-bit lane right by 8 bits.
    const ROTR8_BYTES: [u8; 16] = [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12];

    #[inline(always)]
    unsafe fn rotr16(x: uint32x4_t) -> uint32x4_t {
        vreinterpretq_u32_u16(vrev32q_u16(vreinterpretq_u16_u32(x)))
    }
    #[inline(always)]
    unsafe fn rotr12(x: uint32x4_t) -> uint32x4_t {
        vsriq_n_u32::<12>(vshlq_n_u32::<20>(x), x)
    }
    #[inline(always)]
    unsafe fn rotr8(x: uint32x4_t, idx: uint8x16_t) -> uint32x4_t {
        vreinterpretq_u32_u8(vqtbl1q_u8(vreinterpretq_u8_u32(x), idx))
    }
    #[inline(always)]
    unsafe fn rotr7(x: uint32x4_t) -> uint32x4_t {
        vsriq_n_u32::<7>(vshlq_n_u32::<25>(x), x)
    }
    /// Every 32-bit lane with its bytes reversed: a first output word as the
    /// big-endian integer of the hash's first four bytes.
    #[inline(always)]
    unsafe fn swap_bytes(x: uint32x4_t) -> uint32x4_t {
        vreinterpretq_u32_u8(vrev32q_u8(vreinterpretq_u8_u32(x)))
    }

    /// Independent four-lane compressions run side by side. A quarter-round
    /// is a chain of a dozen dependent operations, so one group leaves most
    /// of a core's vector units idle; with four the units stay busy, and
    /// more groups gain nothing (measured on Apple M5 cores, where one, two,
    /// three and four groups cost 1.55, 1.13, 1.06 and 1.00 times as much
    /// per hash).
    const GROUPS: usize = 4;
    const LANES: usize = 4 * GROUPS;

    /// One 32-bit word of every lane: a vector per group.
    type Wide = [uint32x4_t; GROUPS];
    type State = [[uint32x4_t; 16]; GROUPS];

    /// The state words `a, b, c, d` of a round's eight quarter-rounds: the
    /// column step, then the diagonal step.
    const QUARTERS: [[usize; 4]; 8] = [
        [0, 4, 8, 12],
        [1, 5, 9, 13],
        [2, 6, 10, 14],
        [3, 7, 11, 15],
        [0, 5, 10, 15],
        [1, 6, 11, 12],
        [2, 7, 8, 13],
        [3, 4, 9, 14],
    ];

    /// How much of a quarter-round its caller reads afterwards: all four
    /// state words; `a`, `d` and `c` (the last update of `b` is skipped);
    /// or `a` alone (the second half stops after it). The skipped words
    /// keep stale values.
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Reads {
        All,
        NotB,
        OnlyA,
    }

    /// The quarter-round `G` on the state words `a, b, c, d` of every group.
    /// A message word of `None` is a zero word, whose addition is skipped.
    /// `b` is the last input ready (it ends the previous quarter-round), so
    /// each message word joins `a` before `b` does.
    #[inline(always)]
    unsafe fn g(
        v: &mut State,
        [a, b, c, d]: [usize; 4],
        x: Option<Wide>,
        y: Option<Wide>,
        idx: uint8x16_t,
        reads: Reads,
    ) {
        for (k, v) in v.iter_mut().enumerate() {
            let mut va = v[a];
            if let Some(x) = x {
                va = vaddq_u32(va, x[k]);
            }
            va = vaddq_u32(va, v[b]);
            let mut vd = rotr16(veorq_u32(v[d], va));
            let mut vc = vaddq_u32(v[c], vd);
            let vb = rotr12(veorq_u32(v[b], vc));
            if let Some(y) = y {
                va = vaddq_u32(va, y[k]);
            }
            va = vaddq_u32(va, vb);
            v[a] = va;
            if reads == Reads::OnlyA {
                continue;
            }
            vd = rotr8(veorq_u32(vd, va), idx);
            vc = vaddq_u32(vc, vd);
            v[d] = vd;
            v[c] = vc;
            if reads == Reads::NotB {
                continue;
            }
            v[b] = rotr7(veorq_u32(vb, vc));
        }
    }

    /// Round `r` (zero-based) in full; `word(j)` is message word `j`.
    #[inline(always)]
    unsafe fn round(
        v: &mut State,
        word: impl Fn(usize) -> Option<Wide>,
        r: usize,
        idx: uint8x16_t,
    ) {
        let s = &MSG_SCHEDULE[r];
        g(v, QUARTERS[0], word(s[0]), word(s[1]), idx, Reads::All);
        g(v, QUARTERS[1], word(s[2]), word(s[3]), idx, Reads::All);
        g(v, QUARTERS[2], word(s[4]), word(s[5]), idx, Reads::All);
        g(v, QUARTERS[3], word(s[6]), word(s[7]), idx, Reads::All);
        g(v, QUARTERS[4], word(s[8]), word(s[9]), idx, Reads::All);
        g(v, QUARTERS[5], word(s[10]), word(s[11]), idx, Reads::All);
        g(v, QUARTERS[6], word(s[12]), word(s[13]), idx, Reads::All);
        g(v, QUARTERS[7], word(s[14]), word(s[15]), idx, Reads::All);
    }

    /// The low and high words of the nonces `base, base + 1, ...` (wrapping),
    /// one nonce per lane.
    #[inline(always)]
    unsafe fn nonce_words(base: u64) -> (Wide, Wide) {
        const STEPS: [u32; 4] = [0, 1, 2, 3];
        let steps = vld1q_u32(STEPS.as_ptr());
        let low = vdupq_n_u32(base as u32);
        let high = vdupq_n_u32((base >> 32) as u32);
        let mut lo = [low; GROUPS];
        let mut hi = [high; GROUPS];
        for (k, (lo, hi)) in lo.iter_mut().zip(&mut hi).enumerate() {
            *lo = vaddq_u32(low, vaddq_u32(steps, vdupq_n_u32(4 * k as u32)));
            // A lane whose low word wrapped carries into its high word: the
            // comparison is all ones there, which subtracts as minus one.
            *hi = vsubq_u32(high, vcltq_u32(*lo, low));
        }
        (lo, hi)
    }

    /// The state a one-block root compression of `block_len` bytes starts
    /// from.
    fn initial_state(block_len: u32) -> [u32; 16] {
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(&IV);
        v[8..12].copy_from_slice(&IV[..4]);
        v[14] = block_len;
        v[15] = FLAGS;
        v
    }

    fn scalar_g(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(12);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(8);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(7);
    }

    /// Whether the nonce reaches quarter-round `i` of round 1, for a prefix
    /// of `words` words. The nonce is message words `words` and `words + 1`,
    /// and that quarter-round reads message words `2i` and `2i + 1` (round 1
    /// takes the message in order). A column quarter-round is reached when
    /// it reads a nonce word; a diagonal one when it reads a nonce word or
    /// some column quarter-round was reached, since it takes a state word
    /// from each of them. A prefix of eight words or more leaves the column
    /// step to the prefix alone.
    #[inline(always)]
    fn reached(words: usize, i: usize) -> bool {
        let reads = 2 * i == words || 2 * i + 1 == words || 2 * i == words + 1;
        reads || (words < 8 && i >= 4)
    }

    /// What a scan computes once for its prefix.
    struct Search {
        /// The message words, one per vector: the prefix, then zeros.
        m: [uint32x4_t; 16],
        /// The state after the round-1 quarter-rounds the nonce does not
        /// reach: seven of the eight for a 32-byte prefix, whose nonce
        /// enters in the first diagonal one. Those run in any order with the
        /// reached ones, which share no state word with them until round 2.
        v: [uint32x4_t; 16],
    }

    impl Search {
        /// `m` holds the prefix's `words` words, then zeros.
        #[inline(always)]
        unsafe fn new(m: &[u32; 16], words: usize) -> Self {
            let mut v = initial_state(4 * (words as u32 + 2));
            for (i, quarter) in QUARTERS.into_iter().enumerate() {
                if !reached(words, i) {
                    scalar_g(&mut v, quarter, m[2 * i], m[2 * i + 1]);
                }
            }
            Self {
                m: m.map(|w| vdupq_n_u32(w)),
                v: v.map(|w| vdupq_n_u32(w)),
            }
        }

        /// First output word (`state[0] ^ state[8]`, the hash's bytes 0..4
        /// in little-endian order) of `blake3(prefix ‖ nonce_le)` for the
        /// nonces `base..base + LANES` (wrapping), one per lane, in nonce
        /// order. With `words` a constant every test on it folds away.
        #[inline(always)]
        unsafe fn first_words(&self, words: usize, base: u64, idx: uint8x16_t) -> Wide {
            let (lo, hi) = nonce_words(base);
            let word = |j: usize| {
                if j == words {
                    Some(lo)
                } else if j == words + 1 {
                    Some(hi)
                } else if j < words {
                    Some([self.m[j]; GROUPS])
                } else {
                    None
                }
            };
            let mut state: State = [self.v; GROUPS];
            let v = &mut state;
            // Round 1, as far as the nonce reaches. (Written out, as the
            // rounds below are: every state index must be a constant for
            // the state to live in registers.)
            if reached(words, 0) {
                g(v, QUARTERS[0], word(0), word(1), idx, Reads::All);
            }
            if reached(words, 1) {
                g(v, QUARTERS[1], word(2), word(3), idx, Reads::All);
            }
            if reached(words, 2) {
                g(v, QUARTERS[2], word(4), word(5), idx, Reads::All);
            }
            if reached(words, 3) {
                g(v, QUARTERS[3], word(6), word(7), idx, Reads::All);
            }
            if reached(words, 4) {
                g(v, QUARTERS[4], word(8), word(9), idx, Reads::All);
            }
            if reached(words, 5) {
                g(v, QUARTERS[5], word(10), word(11), idx, Reads::All);
            }
            if reached(words, 6) {
                g(v, QUARTERS[6], word(12), word(13), idx, Reads::All);
            }
            if reached(words, 7) {
                g(v, QUARTERS[7], word(14), word(15), idx, Reads::All);
            }
            round(v, word, 1, idx);
            round(v, word, 2, idx);
            round(v, word, 3, idx);
            round(v, word, 4, idx);
            round(v, word, 5, idx);
            // Round 7, as far as the first output word `v[0] ^ v[8]` reads
            // it. In the diagonal step `v[0]` is the `a` of the first
            // quarter-round and `v[8]` the `c` of the third; the other two
            // reach neither, and the column step owes them nothing: its `b`
            // words 4 and 6 only feed those two.
            let s = &MSG_SCHEDULE[6];
            g(v, QUARTERS[0], word(s[0]), word(s[1]), idx, Reads::NotB);
            g(v, QUARTERS[1], word(s[2]), word(s[3]), idx, Reads::All);
            g(v, QUARTERS[2], word(s[4]), word(s[5]), idx, Reads::NotB);
            g(v, QUARTERS[3], word(s[6]), word(s[7]), idx, Reads::All);
            g(v, QUARTERS[4], word(s[8]), word(s[9]), idx, Reads::OnlyA);
            g(v, QUARTERS[6], word(s[12]), word(s[13]), idx, Reads::NotB);
            let mut out = lo;
            for (out, v) in out.iter_mut().zip(v.iter()) {
                *out = veorq_u32(v[0], v[8]);
            }
            out
        }
    }

    /// The scan of [`first_pow_nonce`] for a prefix of `words` words, `m`
    /// its message words. One vector comparison per batch settles that no
    /// lane's first word comes near the target, almost always; the lanes of
    /// the other batches are taken in nonce order.
    #[inline(always)]
    unsafe fn scan(
        prefix: &[u8],
        m: &[u32; 16],
        words: usize,
        start: u64,
        end: u64,
        target: super::PowTarget,
    ) -> Option<u64> {
        let search = Search::new(m, words);
        let idx = vld1q_u8(ROTR8_BYTES.as_ptr());
        let lanes = target.lanes();
        let last = vdupq_n_u32(lanes.last);
        let mut base = start;
        while base < end {
            let remaining = end - base;
            let out = search.first_words(words, base, idx);
            let mut near = vdupq_n_u32(0);
            for word in out {
                near = vorrq_u32(near, vcleq_u32(swap_bytes(word), last));
            }
            if vmaxvq_u32(near) != 0 {
                let mut first = [0u32; LANES];
                for (k, word) in out.into_iter().enumerate() {
                    vst1q_u32(first.as_mut_ptr().add(4 * k), word);
                }
                // The lanes past `end` (a wrapped nonce included) are not
                // looked at.
                for (nonce, &word) in (base..end).zip(&first) {
                    if lanes.admits(word, prefix, nonce, target) {
                        return Some(nonce);
                    }
                }
            }
            if remaining <= LANES as u64 {
                break;
            }
            base += LANES as u64;
        }
        None
    }

    /// The message block's words for a prefix of whole words: the prefix,
    /// then zeros.
    fn message_words(prefix: &[u8]) -> [u32; 16] {
        debug_assert!(prefix.len() % 4 == 0 && prefix.len() <= super::MAX_PREFIX_LEN);
        let mut m = [0u32; 16];
        for (word, bytes) in m.iter_mut().zip(prefix.chunks_exact(4)) {
            *word = u32::from_le_bytes(bytes.try_into().expect("four-byte prefix word"));
        }
        m
    }

    /// The two seed lengths the provers grind (32 bytes: the boundaries of
    /// the interactive proof and the opening's own searches; 16 bytes: the
    /// Ligerito challenger) each get a kernel built for that length; any
    /// other prefix runs the same code with the length read at run time.
    pub(super) unsafe fn first_pow_nonce(
        prefix: &[u8],
        start: u64,
        end: u64,
        target: super::PowTarget,
    ) -> Option<u64> {
        let m = message_words(prefix);
        match prefix.len() / 4 {
            8 => scan(prefix, &m, 8, start, end, target),
            4 => scan(prefix, &m, 4, start, end, target),
            words => scan(prefix, &m, words, start, end, target),
        }
    }

    /// The first hash words of the nonces `base..base + LANES` (wrapping)
    /// through the kernel a scan of this prefix uses.
    #[cfg(test)]
    pub(super) unsafe fn first_words(prefix: &[u8], base: u64) -> [u32; LANES] {
        let m = message_words(prefix);
        let idx = vld1q_u8(ROTR8_BYTES.as_ptr());
        let out = match prefix.len() / 4 {
            8 => Search::new(&m, 8).first_words(8, base, idx),
            4 => Search::new(&m, 4).first_words(4, base, idx),
            words => Search::new(&m, words).first_words(words, base, idx),
        };
        let mut first = [0u32; LANES];
        for (k, word) in out.into_iter().enumerate() {
            vst1q_u32(first.as_mut_ptr().add(4 * k), word);
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pseudo-random prefixes of every length the grinders use (16 and 32
    /// bytes) plus the edges of the single-block kernel and a length that
    /// takes the scalar path.
    fn prefix(i: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for k in 0..2u64 {
            out.extend_from_slice(blake3::hash(&(i * 2 + k).to_le_bytes()).as_bytes());
        }
        out.truncate(len);
        out
    }
    const LENGTHS: [usize; 6] = [16, 32, 0, 4, 56, 7];

    /// Compare every bit of each output word, not just its leading-zero count.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_words_match_the_blake3_crate() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        for seed in 0..8 {
            for len in (0..=MAX_PREFIX_LEN).step_by(4) {
                let prefix = prefix(seed, len);
                let words: Vec<_> = prefix
                    .chunks_exact(4)
                    .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
                    .collect();
                for base in [0, 1, 4093, (1 << 32) - 3, u64::MAX - 7] {
                    // SAFETY: AVX2 is available; all prefixes and full batches
                    // satisfy the kernel's documented bounds.
                    let actual = unsafe { avx2::first_words(&words, base) };
                    for (lane, word) in actual.into_iter().enumerate() {
                        let mut message = prefix.clone();
                        message.extend_from_slice(&(base + lane as u64).to_le_bytes());
                        let hash = blake3::hash(&message);
                        let expected = u32::from_le_bytes(hash.as_bytes()[..4].try_into().unwrap());
                        assert_eq!(
                            word, expected,
                            "seed {seed} len {len} base {base} lane {lane}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx512_words_match_the_blake3_crate() {
        if !std::is_x86_feature_detected!("avx512f") {
            return;
        }
        for seed in 0..8 {
            for len in (0..=MAX_PREFIX_LEN).step_by(4) {
                let prefix = prefix(seed, len);
                let words: Vec<_> = prefix
                    .chunks_exact(4)
                    .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
                    .collect();
                for base in [0, 1, 4093, (1 << 32) - 3, u64::MAX - 15] {
                    // SAFETY: AVX512F is available and every full batch fits.
                    let actual = unsafe { avx512::first_words(&words, base) };
                    for (lane, word) in actual.into_iter().enumerate() {
                        let mut message = prefix.clone();
                        message.extend_from_slice(&(base + lane as u64).to_le_bytes());
                        let hash = blake3::hash(&message);
                        let expected = u32::from_le_bytes(hash.as_bytes()[..4].try_into().unwrap());
                        assert_eq!(
                            word, expected,
                            "seed {seed} len {len} base {base} lane {lane}"
                        );
                    }
                }
            }
        }
    }

    /// Direct calls pin both x86 kernels even when dispatch selects AVX-512.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_kernels_return_the_same_smallest_nonce() {
        for seed in 0..4 {
            for len in (0..=MAX_PREFIX_LEN).step_by(4) {
                let prefix = prefix(seed + 200, len);
                for start in [0, 4093, (1 << 32) - 9, u64::MAX - 257] {
                    for count in [0, 1, 7, 8, 15, 16, 17, 31, 32, 33, 257] {
                        let end = start + count;
                        for bits in [0u32, 1, 5, 8, 31, 32, 33, 256, 257] {
                            let expected = (start..end).find(|&n| pow_ok(&prefix, n, bits));
                            if std::is_x86_feature_detected!("avx2") {
                                // SAFETY: the feature is checked and prefix is bounded.
                                let actual =
                                    unsafe { avx2::first_pow_nonce(&prefix, start, end, bits.into()) };
                                assert_eq!(
                                    actual, expected,
                                    "AVX2 len {len} start {start} count {count} bits {bits}"
                                );
                            }
                            if std::is_x86_feature_detected!("avx512f") {
                                // SAFETY: the feature is checked and prefix is bounded.
                                let actual =
                                    unsafe { avx512::first_pow_nonce(&prefix, start, end, bits.into()) };
                                assert_eq!(
                                    actual, expected,
                                    "AVX512 len {len} start {start} count {count} bits {bits}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Every bit of the NEON kernel's first words, for every prefix length
    /// in whole words (16 and 32 bytes take the kernels built for them) and
    /// bases across a `2^32` nonce boundary and the end of the nonce space.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_words_match_the_blake3_crate() {
        for seed in 0..8 {
            for len in (0..=MAX_PREFIX_LEN).step_by(4) {
                let prefix = prefix(seed, len);
                for base in [0, 1, 4093, (1 << 32) - 3, (1 << 32) - 16, u64::MAX - 7] {
                    // SAFETY: NEON is a baseline feature of every aarch64
                    // target; the prefix leaves two nonce words in the block.
                    let actual = unsafe { neon::first_words(&prefix, base) };
                    for (lane, word) in actual.into_iter().enumerate() {
                        let nonce = base.wrapping_add(lane as u64);
                        let mut message = prefix.clone();
                        message.extend_from_slice(&nonce.to_le_bytes());
                        let hash = blake3::hash(&message);
                        let expected = u32::from_le_bytes(hash.as_bytes()[..4].try_into().unwrap());
                        assert_eq!(
                            word, expected,
                            "seed {seed} len {len} base {base} lane {lane}"
                        );
                    }
                }
            }
        }
    }

    /// Scans that start off the batch grid, end inside a batch or at the end
    /// of the nonce space, or admit every hash, against the reference hash,
    /// for every prefix length in whole words.
    #[test]
    fn scans_match_the_reference_hash_at_every_prefix_length() {
        for seed in 0..4 {
            for len in (0..=MAX_PREFIX_LEN).step_by(4) {
                let prefix = prefix(seed, len);
                for (start, end, bits) in [
                    (0u64, 1 << 12, 9u32),
                    (3, 5000, 7),
                    (1021, 1031, 2),
                    ((1 << 32) - 5, (1 << 32) + 300, 5),
                    (u64::MAX - 13, u64::MAX, 3),
                    (u64::MAX - 40, u64::MAX, 4),
                    (17, 18, 0),
                    (100, 100, 0),
                    (0, 40, 20),
                ] {
                    let expected = (start..end).find(|&n| pow_ok(&prefix, n, bits));
                    assert_eq!(
                        first_pow_nonce(&prefix, start, end, bits),
                        expected,
                        "seed {seed} len {len} range {start}..{end} bits {bits}"
                    );
                }
            }
        }
    }

    #[test]
    fn range_edges_match_the_serial_scan() {
        for len in 0..=MAX_PREFIX_LEN {
            let prefix = prefix(700 + len as u64, len);
            for start in [0, (1 << 32) - 9, u64::MAX - 17] {
                for count in [0, 1, 7, 8, 9, 15, 16, 17] {
                    let end = start + count;
                    for bits in [0, 1, 5, 31, 32, 33, 256, 257] {
                        let expected = (start..end).find(|&nonce| pow_ok(&prefix, nonce, bits));
                        assert_eq!(
                            first_pow_nonce(&prefix, start, end, bits),
                            expected,
                            "len {len} start {start} count {count} bits {bits}"
                        );
                    }
                }
            }
            assert_eq!(first_pow_nonce(&prefix, 17, 4, 0), None);
            assert_eq!(first_pow_nonce(&prefix, u64::MAX, u64::MAX, 0), None);
        }
    }

    /// The lanes reproduce `blake3::hash` bit for bit (the first word is
    /// what the scan decides on), including across a 2^32 nonce boundary.
    #[test]
    fn lanes_match_the_blake3_crate() {
        for s in 0..6u64 {
            for len in LENGTHS {
                let seed = prefix(s, len);
                for start in [0u64, 1, 5, 4093, (1 << 32) - 3, u64::MAX - 9] {
                    for n in start..start.saturating_add(40) {
                        let mut buf = seed.clone();
                        buf.extend_from_slice(&n.to_le_bytes());
                        let reference = blake3::hash(&buf);
                        let bytes = reference.as_bytes();
                        // A range that forces the scan to test exactly this
                        // nonce with a threshold it meets: `bits` = its own
                        // leading-zero count (capped at 32 for the lane check).
                        let lz = leading_zero_bits(&bytes[..4]).min(32);
                        assert_eq!(
                            first_pow_nonce(&seed, n, n + 1, lz),
                            Some(n),
                            "len {len} seed {s} nonce {n}"
                        );
                        if lz < 32 {
                            assert_eq!(
                                first_pow_nonce(&seed, n, n + 1, lz + 1),
                                None,
                                "len {len} seed {s} nonce {n}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Range scans return the serial scan's smallest hit, or none.
    #[test]
    fn range_scans_match_the_serial_scan() {
        for s in 0..4u64 {
            for len in LENGTHS {
                let seed = prefix(s, len);
                for bits in [0u32, 1, 3, 6, 9, 12] {
                    for (start, n) in [
                        (0u64, 1u64),
                        (0, 3),
                        (7, 4097),
                        (1 << 20, 5000),
                        ((1 << 32) - 5, 1000),
                    ] {
                        let expected = (start..start + n).find(|&x| pow_ok(&seed, x, bits));
                        assert_eq!(
                            first_pow_nonce(&seed, start, start + n, bits),
                            expected,
                            "len {len} seed {s} bits {bits} start {start}"
                        );
                    }
                }
            }
        }
    }

    /// The pool-wide search returns the serial minimum for both seed widths.
    #[cfg(feature = "parallel")]
    #[test]
    fn pool_search_returns_the_serial_minimum() {
        for s in 0..3u64 {
            for len in [16usize, 32] {
                let seed = prefix(s + 40, len);
                for bits in [12u32, 14] {
                    let serial = (0..u64::MAX).find(|&x| pow_ok(&seed, x, bits));
                    assert_eq!(
                        smallest_pow_nonce(&seed, bits),
                        serial,
                        "len {len} seed {s} bits {bits}"
                    );
                }
            }
        }
    }

    #[cfg(feature = "parallel")]
    #[test]
    fn pool_search_preserves_minimum_across_threads_and_chunks() {
        for threads in [1, 2, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                for seed in 100..104 {
                    for len in [7, 16, 32, 56] {
                        let prefix = prefix(seed, len);
                        for bits in [1u32, 8, 12] {
                            let expected = (0..u64::MAX).find(|&n| pow_ok(&prefix, n, bits));
                            assert_eq!(
                                smallest_pow_nonce_with::<4>(&prefix, bits.into()),
                                expected
                            );
                            assert_eq!(
                                smallest_pow_nonce_with::<8>(&prefix, bits.into()),
                                expected
                            );
                            assert_eq!(
                                smallest_pow_nonce_with::<10>(&prefix, bits.into()),
                                expected
                            );
                        }
                    }
                }
            });
        }
    }

    /// The first eight bytes of the reference hash, as a big-endian integer.
    fn first_eight(prefix: &[u8], nonce: u64) -> u64 {
        let mut message = prefix.to_vec();
        message.extend_from_slice(&nonce.to_le_bytes());
        u64::from_be_bytes(blake3::hash(&message).as_bytes()[..8].try_into().unwrap())
    }

    /// `LeadingZeros(k)` and `AtMost((2^64 >> k) - 1)` accept the same
    /// hashes for every `k <= 64`, so the two rules meet at whole bits.
    #[test]
    fn a_threshold_at_a_power_of_two_is_the_leading_zeros_rule() {
        for s in 0..3u64 {
            let seed = prefix(s + 300, 32);
            for bits in 0..=64u32 {
                let max = u64::MAX.checked_shr(bits).unwrap_or(0);
                for nonce in 0..300u64 {
                    assert_eq!(
                        pow_ok(&seed, nonce, PowTarget::AtMost(max)),
                        pow_ok(&seed, nonce, bits),
                        "seed {s} bits {bits} nonce {nonce}"
                    );
                }
                if bits <= 12 {
                    assert_eq!(
                        first_pow_nonce(&seed, 0, 1 << 16, PowTarget::AtMost(max)),
                        first_pow_nonce(&seed, 0, 1 << 16, bits),
                        "seed {s} bits {bits}"
                    );
                }
            }
        }
    }

    /// Threshold scans return the reference scan's smallest hit, or none,
    /// for thresholds on both sides of a first-word boundary: the lanes
    /// decide on the first hash word and recompute the hash only when that
    /// word equals the threshold's.
    #[test]
    fn threshold_scans_match_the_serial_scan() {
        for s in 0..4u64 {
            for len in LENGTHS {
                let seed = prefix(s + 500, len);
                // Thresholds cut at the first eight bytes of actual hashes, so
                // the equal-first-word path runs with hashes on either side.
                let mut thresholds = vec![0, 1, u64::MAX, u64::MAX - 1, 1 << 32, (1 << 32) - 1];
                for nonce in [3u64, 40, 77] {
                    let value = first_eight(&seed, nonce);
                    thresholds.extend([value, value.wrapping_sub(1), value.wrapping_add(1)]);
                    // The same first word with the lowest and highest tails.
                    thresholds.extend([value & !0xffff_ffff, value | 0xffff_ffff]);
                }
                for shift in [1u32, 3, 7, 11] {
                    thresholds.push((u64::MAX >> shift) / 3 * 2);
                }
                for max in thresholds {
                    let target = PowTarget::AtMost(max);
                    for (start, n) in [(0u64, 1u64), (0, 90), (7, 4097), ((1 << 32) - 5, 600)] {
                        let expected =
                            (start..start + n).find(|&x| first_eight(&seed, x) <= max);
                        assert_eq!(
                            first_pow_nonce(&seed, start, start + n, target),
                            expected,
                            "len {len} seed {s} max {max:#x} start {start}"
                        );
                        if let Some(nonce) = expected {
                            assert!(pow_ok(&seed, nonce, target));
                        }
                    }
                }
            }
        }
    }

    /// The pool-wide search returns the serial minimum under a threshold,
    /// on both sides of the point where the search stays on the calling
    /// thread (`2^12` expected hashes).
    #[cfg(feature = "parallel")]
    #[test]
    fn pool_search_returns_the_serial_minimum_under_a_threshold() {
        for s in 0..3u64 {
            for len in [16usize, 32] {
                let seed = prefix(s + 80, len);
                // One hash in 2^10.5, 2^12.5 and 2^14.3.
                for max in [u64::MAX / 1448, u64::MAX / 5793, u64::MAX / 20171] {
                    let target = PowTarget::AtMost(max);
                    assert_eq!(target.is_light(), max == u64::MAX / 1448);
                    let serial = (0..u64::MAX).find(|&x| first_eight(&seed, x) <= max);
                    assert_eq!(
                        smallest_pow_nonce(&seed, target),
                        serial,
                        "len {len} seed {s} max {max:#x}"
                    );
                    assert_eq!(scan_pow_nonce(&seed, target), serial);
                }
            }
        }
        assert!(PowTarget::LeadingZeros(11).is_light());
        assert!(!PowTarget::LeadingZeros(12).is_light());
    }

    /// A search too short for the pool is the serial scan, with its nonce.
    #[cfg(feature = "parallel")]
    #[test]
    fn short_searches_return_the_serial_minimum() {
        for s in 0..3u64 {
            for len in [16usize, 32] {
                let seed = prefix(s + 60, len);
                for bits in [0u32, 1, 5, 11] {
                    let serial = (0..u64::MAX).find(|&x| pow_ok(&seed, x, bits));
                    assert_eq!(
                        smallest_pow_nonce(&seed, bits),
                        serial,
                        "len {len} seed {s} bits {bits}"
                    );
                    assert_eq!(scan_pow_nonce(&seed, bits), serial);
                }
            }
        }
    }

    /// Thresholds above 32 bits fall back to the full hash comparison.
    #[test]
    fn wide_thresholds_use_the_full_hash() {
        for len in [16usize, 32] {
            let seed = prefix(99, len);
            // No short input has 40 leading zero bits with noticeable
            // probability: a short range must report none, exactly like the
            // serial scan.
            assert_eq!(first_pow_nonce(&seed, 0, 20_000, 40), None);
            assert_eq!((0..20_000u64).find(|&n| pow_ok(&seed, n, 40)), None);
        }
    }

    /// Run alone in a release build with --ignored --nocapture. The nonce
    /// ranges and seeds are fixed; difficulty 257 forces every lane to run.
    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "isolated grinding kernel benchmark"]
    fn benchmark_x86_nonce_kernels() {
        use std::{hint::black_box, time::Instant};
        type Scan = unsafe fn(&[u8], u64, u64, PowTarget) -> Option<u64>;
        let kernels: [(&str, bool, Scan); 3] = [
            (
                "avx2",
                std::is_x86_feature_detected!("avx2"),
                avx2::first_pow_nonce,
            ),
            (
                "avx512-generic",
                std::is_x86_feature_detected!("avx512f"),
                avx512::first_pow_nonce_generic,
            ),
            (
                "avx512",
                std::is_x86_feature_detected!("avx512f"),
                avx512::first_pow_nonce,
            ),
        ];
        for (name, available, scan) in kernels {
            if !available {
                continue;
            }
            for len in [16, 32] {
                let seeds: Vec<_> = (0..8).map(|i| prefix(i + 500, len)).collect();
                for trial in 0..6 {
                    let start = Instant::now();
                    for seed in &seeds {
                        // SAFETY: the feature is checked, prefixes are whole
                        // words, and the range is bounded far below u64::MAX.
                        assert_eq!(unsafe { scan(black_box(seed), 0, 1 << 18, PowTarget::LeadingZeros(257)) }, None);
                    }
                    let elapsed_ns = start.elapsed().as_nanos();
                    eprintln!(
                        "{{\"benchmark\":\"grinding-kernel\",\"kernel\":\"{name}\",\"prefix_bytes\":{len},\"trial\":{trial},\"warmup\":{},\"nonces\":{},\"elapsed_ns\":{elapsed_ns}}}",
                        trial == 0,
                        8 << 18
                    );
                }
            }
        }
    }

    /// Compares search policy on identical seeds, independently of proof
    /// transcript variation. Run alone with RAYON_NUM_THREADS=16.
    #[cfg(feature = "parallel")]
    #[test]
    #[ignore = "isolated grinding scheduling benchmark"]
    fn benchmark_nonce_scheduling() {
        use std::{hint::black_box, time::Instant};
        type Search = fn(&[u8], u32) -> Option<u64>;
        let searches: [(&str, Search); 6] = [
            ("serial", |prefix, bits| {
                first_pow_nonce(prefix, 0, u64::MAX, bits)
            }),
            ("parallel16", |prefix, bits| {
                smallest_pow_nonce_with::<4>(prefix, bits.into())
            }),
            ("parallel64", |prefix, bits| {
                smallest_pow_nonce_with::<6>(prefix, bits.into())
            }),
            ("parallel256", |prefix, bits| {
                smallest_pow_nonce_with::<8>(prefix, bits.into())
            }),
            ("parallel1024", |prefix, bits| {
                smallest_pow_nonce_with::<10>(prefix, bits.into())
            }),
            ("parallel4096", |prefix, bits| {
                smallest_pow_nonce_with::<12>(prefix, bits.into())
            }),
        ];
        let seeds: Vec<_> = (0..32).map(|i| prefix(i + 600, 32)).collect();
        let threads = rayon::current_num_threads();
        for bits in [10, 12, 14, 16, 18, 20] {
            let expected: Vec<_> = seeds
                .iter()
                .map(|seed| first_pow_nonce(seed, 0, u64::MAX, bits))
                .collect();
            for trial in 0..4 {
                for (name, search) in searches {
                    let start = Instant::now();
                    for (seed, expected) in seeds.iter().zip(&expected) {
                        assert_eq!(search(black_box(seed), bits), *expected);
                    }
                    let elapsed_ns = start.elapsed().as_nanos();
                    eprintln!(
                        "{{\"benchmark\":\"grinding-scheduling\",\"search\":\"{name}\",\"bits\":{bits},\"threads\":{threads},\"trial\":{trial},\"warmup\":{},\"seeds\":32,\"elapsed_ns\":{elapsed_ns}}}",
                        trial == 0
                    );
                }
            }
        }
    }
}
