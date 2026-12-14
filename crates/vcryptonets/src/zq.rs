//! Arithmetic modulo one word-sized prime `p < 2^62`, and the two transforms
//! of length `n` over it: the negacyclic one (the CRT of `Z_p[Y]/(Y^n + 1)`,
//! for the ring products of the scheme) and the cyclic one (the CRT of
//! `Z_p[Y]/(Y^n − 1)`, for the quotients of the proof).

/// A prime `p` with `2^32 ≤ p < 2^62` and its Barrett constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modulus {
    pub p: u64,
    /// The bit length `s` of `p`.
    bits: u32,
    /// `⌊2^(2s) / p⌋ < 2^(s+1)`.
    barrett: u64,
    /// `2^64 mod p`.
    r64: u64,
}

impl Modulus {
    pub fn new(p: u64) -> Self {
        assert!(p >= 1 << 32 && p < 1 << 62, "prime out of the supported range");
        assert!(p & 1 == 1);
        let bits = 64 - p.leading_zeros();
        let barrett = ((1u128 << (2 * bits)) / u128::from(p)) as u64;
        let r64 = ((1u128 << 64) % u128::from(p)) as u64;
        Self { p, bits, barrett, r64 }
    }

    pub fn bits(&self) -> u32 {
        self.bits
    }

    /// `x mod p` for `x < 2^(2s)` (in particular for a product of two
    /// residues, and for every `x < 2^64`).
    #[inline(always)]
    pub fn reduce_wide(&self, x: u128) -> u64 {
        debug_assert!(x >> (2 * self.bits) == 0);
        let high = (x >> (self.bits - 1)) as u64;
        let estimate = ((u128::from(high) * u128::from(self.barrett)) >> (self.bits + 1)) as u64;
        let mut r = (x as u64).wrapping_sub(estimate.wrapping_mul(self.p));
        if r >= self.p {
            r -= self.p;
        }
        if r >= self.p {
            r -= self.p;
        }
        debug_assert!(r < self.p);
        r
    }

    /// `x mod p` for any `x < 2^64`.
    #[inline(always)]
    pub fn reduce(&self, x: u64) -> u64 {
        self.reduce_wide(u128::from(x))
    }

    /// `x mod p` for any `x < 2^128`.
    #[inline(always)]
    pub fn reduce_u128(&self, x: u128) -> u64 {
        let high = self.reduce((x >> 64) as u64);
        let low = self.reduce(x as u64);
        self.add(self.mul(high, self.r64), low)
    }

    /// `x mod p` for a signed word.
    #[inline(always)]
    pub fn reduce_i64(&self, x: i64) -> u64 {
        if x >= 0 {
            self.reduce(x as u64)
        } else {
            self.neg(self.reduce(x.unsigned_abs()))
        }
    }

    /// `x mod p` for a signed double word.
    #[inline(always)]
    pub fn reduce_i128(&self, x: i128) -> u64 {
        if x >= 0 {
            self.reduce_u128(x as u128)
        } else {
            self.neg(self.reduce_u128(x.unsigned_abs()))
        }
    }

    #[inline(always)]
    pub fn add(&self, a: u64, b: u64) -> u64 {
        let s = a + b;
        if s >= self.p { s - self.p } else { s }
    }

    #[inline(always)]
    pub fn sub(&self, a: u64, b: u64) -> u64 {
        if a >= b { a - b } else { a + self.p - b }
    }

    #[inline(always)]
    pub fn neg(&self, a: u64) -> u64 {
        if a == 0 { 0 } else { self.p - a }
    }

    #[inline(always)]
    pub fn mul(&self, a: u64, b: u64) -> u64 {
        self.reduce_wide(u128::from(a) * u128::from(b))
    }

    pub fn pow(&self, mut base: u64, mut exp: u64) -> u64 {
        let mut acc = 1u64;
        while exp > 0 {
            if exp & 1 == 1 {
                acc = self.mul(acc, base);
            }
            base = self.mul(base, base);
            exp >>= 1;
        }
        acc
    }

    pub fn inv(&self, a: u64) -> u64 {
        assert!(a % self.p != 0, "zero has no inverse");
        self.pow(a % self.p, self.p - 2)
    }

    /// The companion `⌊w·2^64 / p⌋` of a fixed multiplicand `w < p`.
    #[inline]
    pub fn shoup(&self, w: u64) -> u64 {
        debug_assert!(w < self.p);
        ((u128::from(w) << 64) / u128::from(self.p)) as u64
    }

    /// `a·w mod p` in `[0, 2p)` for any word `a`, with `w < p` and its
    /// companion.
    #[inline(always)]
    pub fn mul_shoup_lazy(&self, a: u64, w: u64, companion: u64) -> u64 {
        let estimate = ((u128::from(a) * u128::from(companion)) >> 64) as u64;
        a.wrapping_mul(w).wrapping_sub(estimate.wrapping_mul(self.p))
    }

    /// `a·w mod p`, canonical.
    #[inline(always)]
    pub fn mul_shoup(&self, a: u64, w: u64, companion: u64) -> u64 {
        let r = self.mul_shoup_lazy(a, w, companion);
        if r >= self.p { r - self.p } else { r }
    }

    /// Whether `a` is a nonzero square.
    pub fn is_square(&self, a: u64) -> bool {
        self.pow(a, (self.p - 1) / 2) == 1
    }
}

fn mulmod_u64(a: u64, b: u64, m: u64) -> u64 {
    ((u128::from(a) * u128::from(b)) % u128::from(m)) as u64
}

fn powmod_u64(mut base: u64, mut exp: u64, m: u64) -> u64 {
    let mut acc = 1u64;
    base %= m;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mulmod_u64(acc, base, m);
        }
        base = mulmod_u64(base, base, m);
        exp >>= 1;
    }
    acc
}

/// Miller–Rabin with the first twelve primes as bases: deterministic below
/// `3.3·10^24`, hence for every word.
pub fn is_prime(n: u64) -> bool {
    const BASES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];
    if n < 2 {
        return false;
    }
    for p in BASES {
        if n % p == 0 {
            return n == p;
        }
    }
    let (mut d, mut s) = (n - 1, 0);
    while d % 2 == 0 {
        d /= 2;
        s += 1;
    }
    'bases: for a in BASES {
        let mut x = powmod_u64(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..s {
            x = mulmod_u64(x, x, n);
            if x == n - 1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

/// The largest prime `p ≤ 2^log2_x` with `p ≡ 1 (mod step)`, not in `avoid`.
pub fn prime_below(log2_x: f64, step: u64, avoid: &[u64]) -> u64 {
    let bound = 2f64.powf(log2_x) as u64;
    let mut a = (bound - 1) / step;
    loop {
        let p = a * step + 1;
        if is_prime(p) && !avoid.contains(&p) {
            return p;
        }
        a -= 1;
    }
}

/// The smallest prime `p > 2^log2_x` with `p ≡ 1 (mod step)`, not in `avoid`.
pub fn prime_above(log2_x: f64, step: u64, avoid: &[u64]) -> u64 {
    let bound = 2f64.powf(log2_x) as u64;
    let mut a = bound / step + 1;
    loop {
        let p = a * step + 1;
        if is_prime(p) && !avoid.contains(&p) {
            return p;
        }
        a += 1;
    }
}

fn bit_reverse(x: usize, bits: u32) -> usize {
    if bits == 0 { 0 } else { x.reverse_bits() >> (usize::BITS - bits) }
}

/// The transforms of length `n` over one prime `p ≡ 1 (mod 2n)`.
#[derive(Clone, Debug)]
pub struct Ntt {
    pub modulus: Modulus,
    pub n: usize,
    /// `ψ^brv(i)` and companions, `ψ` a primitive `2n`-th root of unity.
    psi: Vec<(u64, u64)>,
    /// `ψ^(−brv(i))` and companions.
    psi_inv: Vec<(u64, u64)>,
    /// `n^(−1)` and its companion.
    n_inv: (u64, u64),
    /// `ψ^j` and companions, in natural order (the cyclic twist).
    twist: Vec<(u64, u64)>,
    /// `ψ^(−j)` and companions.
    untwist: Vec<(u64, u64)>,
}

impl Ntt {
    pub fn new(p: u64, n: usize) -> Self {
        assert!(n.is_power_of_two() && n >= 2);
        let modulus = Modulus::new(p);
        let two_n = 2 * n as u64;
        assert!((p - 1) % two_n == 0, "the prime does not split Y^n + 1");
        // A primitive 2n-th root of unity: x^((p−1)/2n) for the first x whose
        // power has order exactly 2n.
        let mut psi = 0;
        for x in 2..p {
            let candidate = modulus.pow(x, (p - 1) / two_n);
            if modulus.pow(candidate, n as u64) == p - 1 {
                psi = candidate;
                break;
            }
        }
        let psi_inverse = modulus.inv(psi);
        let log_n = n.trailing_zeros();
        let powers = |root: u64| -> Vec<u64> {
            let mut out = Vec::with_capacity(n);
            let mut current = 1u64;
            for _ in 0..n {
                out.push(current);
                current = modulus.mul(current, root);
            }
            out
        };
        let with_companion = |w: u64| (w, modulus.shoup(w));
        let natural = powers(psi);
        let natural_inverse = powers(psi_inverse);
        let reversed = |table: &[u64]| -> Vec<(u64, u64)> {
            (0..n).map(|i| with_companion(table[bit_reverse(i, log_n)])).collect()
        };
        Self {
            modulus,
            n,
            psi: reversed(&natural),
            psi_inv: reversed(&natural_inverse),
            n_inv: with_companion(modulus.inv(n as u64)),
            twist: natural.iter().map(|&w| with_companion(w)).collect(),
            untwist: natural_inverse.iter().map(|&w| with_companion(w)).collect(),
        }
    }

    /// In place: coefficients (canonical) to the values at the odd powers of
    /// `ψ`, in bit-reversed order (canonical).
    pub fn forward(&self, a: &mut [u64]) {
        debug_assert_eq!(a.len(), self.n);
        let m = &self.modulus;
        let p = m.p;
        let two_p = 2 * p;
        let n = self.n;
        // Harvey's butterflies with values kept in [0, 4p).
        let mut t = n;
        let mut groups = 1;
        while groups < n {
            t >>= 1;
            for i in 0..groups {
                let (w, companion) = self.psi[groups + i];
                let start = 2 * i * t;
                let (low, high) = a[start..start + 2 * t].split_at_mut(t);
                for (x, y) in low.iter_mut().zip(high.iter_mut()) {
                    let mut u = *x;
                    if u >= two_p {
                        u -= two_p;
                    }
                    let v = m.mul_shoup_lazy(*y, w, companion);
                    *x = u + v;
                    *y = u + two_p - v;
                }
            }
            groups <<= 1;
        }
        for x in a.iter_mut() {
            let mut v = *x;
            if v >= two_p {
                v -= two_p;
            }
            if v >= p {
                v -= p;
            }
            *x = v;
        }
    }

    /// In place: the inverse of [`Self::forward`].
    pub fn inverse(&self, a: &mut [u64]) {
        debug_assert_eq!(a.len(), self.n);
        let m = &self.modulus;
        let p = m.p;
        let two_p = 2 * p;
        let n = self.n;
        // Gentleman–Sande butterflies with values kept in [0, 2p).
        let mut t = 1;
        let mut groups = n;
        while groups > 1 {
            let half = groups >> 1;
            for i in 0..half {
                let (w, companion) = self.psi_inv[half + i];
                let start = 2 * i * t;
                let (low, high) = a[start..start + 2 * t].split_at_mut(t);
                for (x, y) in low.iter_mut().zip(high.iter_mut()) {
                    let u = *x;
                    let v = *y;
                    let mut sum = u + v;
                    if sum >= two_p {
                        sum -= two_p;
                    }
                    *x = sum;
                    *y = m.mul_shoup_lazy(u + two_p - v, w, companion);
                }
            }
            t <<= 1;
            groups = half;
        }
        let (w, companion) = self.n_inv;
        for x in a.iter_mut() {
            *x = m.mul_shoup(*x, w, companion);
        }
    }

    /// In place: coefficients to the values at the `n`-th roots of unity (the
    /// even powers of `ψ`), in the order of [`Self::forward`].
    pub fn forward_cyclic(&self, a: &mut [u64]) {
        let m = &self.modulus;
        for (x, &(w, companion)) in a.iter_mut().zip(&self.untwist) {
            *x = m.mul_shoup(*x, w, companion);
        }
        self.forward(a);
    }

    /// In place: the inverse of [`Self::forward_cyclic`].
    pub fn inverse_cyclic(&self, a: &mut [u64]) {
        self.inverse(a);
        let m = &self.modulus;
        for (x, &(w, companion)) in a.iter_mut().zip(&self.twist) {
            *x = m.mul_shoup(*x, w, companion);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *state >> 1
    }

    #[test]
    fn barrett_matches_division() {
        let mut state = 7;
        for bits in [40.0, 47.3, 50.0, 55.0, 61.9] {
            let p = prime_below(bits, 8192, &[]);
            let m = Modulus::new(p);
            for _ in 0..2000 {
                let (a, b) = (lcg(&mut state) % p, lcg(&mut state) % p);
                assert_eq!(m.mul(a, b), mulmod_u64(a, b, p));
                let x = (u128::from(lcg(&mut state)) << 64) | u128::from(lcg(&mut state) << 1);
                assert_eq!(u128::from(m.reduce_u128(x)), x % u128::from(p));
                let w = lcg(&mut state) % p;
                assert_eq!(m.mul_shoup(a, w, m.shoup(w)), mulmod_u64(a, w, p));
            }
            assert_eq!(m.mul(m.inv(12345), 12345), 1);
        }
    }

    #[test]
    fn primes_have_the_requested_form() {
        let p = prime_below(45.5, 8192, &[]);
        assert!(is_prime(p) && p % 8192 == 1 && (p as f64).log2() <= 45.5);
        let q = prime_below(45.5, 8192, &[p]);
        assert!(q < p && is_prime(q) && q % 8192 == 1);
        let r = prime_above(40.0, 8192, &[]);
        assert!(is_prime(r) && r % 8192 == 1 && r > 1 << 40);
        assert!(!is_prime(1 << 40) && is_prime(1_000_000_007));
    }

    fn schoolbook(a: &[u64], b: &[u64], p: u64, sign: bool) -> Vec<u64> {
        let n = a.len();
        let mut out = vec![0u64; n];
        for i in 0..n {
            for j in 0..n {
                let prod = mulmod_u64(a[i], b[j], p);
                let k = (i + j) % n;
                if i + j >= n && sign {
                    out[k] = (out[k] + p - prod) % p;
                } else {
                    out[k] = (out[k] + prod) % p;
                }
            }
        }
        out
    }

    #[test]
    fn transforms_multiply_in_both_rings() {
        let mut state = 99;
        for n in [8usize, 64, 256] {
            let p = prime_below(50.0, 2 * n as u64, &[]);
            let ntt = Ntt::new(p, n);
            let a: Vec<u64> = (0..n).map(|_| lcg(&mut state) % p).collect();
            let b: Vec<u64> = (0..n).map(|_| lcg(&mut state) % p).collect();
            // Round trips.
            let mut x = a.clone();
            ntt.forward(&mut x);
            ntt.inverse(&mut x);
            assert_eq!(x, a);
            let mut x = a.clone();
            ntt.forward_cyclic(&mut x);
            ntt.inverse_cyclic(&mut x);
            assert_eq!(x, a);
            // Products.
            for (negacyclic, expected) in
                [(true, schoolbook(&a, &b, p, true)), (false, schoolbook(&a, &b, p, false))]
            {
                let (mut x, mut y) = (a.clone(), b.clone());
                if negacyclic {
                    ntt.forward(&mut x);
                    ntt.forward(&mut y);
                } else {
                    ntt.forward_cyclic(&mut x);
                    ntt.forward_cyclic(&mut y);
                }
                let mut z: Vec<u64> =
                    x.iter().zip(&y).map(|(&u, &v)| ntt.modulus.mul(u, v)).collect();
                if negacyclic {
                    ntt.inverse(&mut z);
                } else {
                    ntt.inverse_cyclic(&mut z);
                }
                assert_eq!(z, expected);
            }
        }
    }
}
