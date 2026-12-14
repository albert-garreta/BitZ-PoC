//! The proof ring `H_q = Z_q[X]/(φ)`, `q = p_0 ⋯ p_{U−1}`, `φ ≡ X^4 − c_u
//! (mod p_u)` irreducible modulo every prime: `H_q ≅ ∏_u F_{p_u^4}`.
//!
//! An element is held by its `U × 4` residues (coordinate `i` at prime `u` is
//! the coefficient of `X^i` modulo `p_u`). Challenges are uniform elements;
//! the soundness analysis runs prime by prime, where each component is a
//! uniform element of a field of `p_u^4` elements.

use crate::zq::Modulus;
use bitz::transcript::traits::Transcript;

/// The extension degree.
pub const D: usize = 4;
/// The most primes a modulus chain may have.
pub const MAX_PRIMES: usize = 4;

/// An element of `H_q` (zero at the unused primes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct H(pub [[u64; D]; MAX_PRIMES]);

impl H {
    pub const ZERO: H = H([[0; D]; MAX_PRIMES]);
}

/// A constant of `Z_q` by its residues (zero at the unused primes).
pub type Scalar = [u64; MAX_PRIMES];

/// The ring: the primes and the non-residue of each.
#[derive(Clone, Debug)]
pub struct Hq {
    pub moduli: Vec<Modulus>,
    /// `c_u`: the least quadratic non-residue modulo `p_u`. As `p_u ≡ 1
    /// (mod 4)`, `X^4 − c_u` is irreducible exactly when `c_u` is a
    /// non-square.
    pub c: Vec<u64>,
    /// The inverses of 2 and of 6 (interpolation on the nodes 0, 1, 2, 3).
    inv2: Scalar,
    inv6: Scalar,
}

impl Hq {
    pub fn new(primes: &[u64]) -> Self {
        assert!(!primes.is_empty() && primes.len() <= MAX_PRIMES);
        let moduli: Vec<Modulus> = primes.iter().map(|&p| Modulus::new(p)).collect();
        let mut c = Vec::new();
        let (mut inv2, mut inv6) = ([0; MAX_PRIMES], [0; MAX_PRIMES]);
        for (u, m) in moduli.iter().enumerate() {
            assert!(m.p % 4 == 1, "the primes are 1 mod 4");
            c.push((2..).find(|&x| !m.is_square(x)).expect("a non-residue"));
            inv2[u] = m.inv(2);
            inv6[u] = m.inv(6);
        }
        Self { moduli, c, inv2, inv6 }
    }

    pub fn primes(&self) -> usize {
        self.moduli.len()
    }

    pub fn one(&self) -> H {
        self.from_u64(1)
    }

    /// The constant `value` (an integer below every prime is its own residue).
    pub fn from_u64(&self, value: u64) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            out.0[u][0] = m.reduce(value);
        }
        out
    }

    pub fn from_i64(&self, value: i64) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            out.0[u][0] = m.reduce_i64(value);
        }
        out
    }

    /// The constant with the given residues.
    pub fn from_scalar(&self, s: &Scalar) -> H {
        let mut out = H::ZERO;
        for u in 0..self.primes() {
            out.0[u][0] = s[u];
        }
        out
    }

    /// The residues of an integer given by 64-bit limbs, least significant
    /// first.
    pub fn scalar_from_limbs(&self, limbs: &[u64]) -> Scalar {
        let mut out = [0; MAX_PRIMES];
        for (u, m) in self.moduli.iter().enumerate() {
            let radix = m.reduce_u128(1u128 << 64);
            let mut acc = 0u64;
            for &limb in limbs.iter().rev() {
                acc = m.add(m.mul(acc, radix), m.reduce(limb));
            }
            out[u] = acc;
        }
        out
    }

    pub fn scalar_from_u128(&self, value: u128) -> Scalar {
        self.scalar_from_limbs(&[value as u64, (value >> 64) as u64])
    }

    pub fn scalar_from_i128(&self, value: i128) -> Scalar {
        let mut out = self.scalar_from_u128(value.unsigned_abs());
        if value < 0 {
            for (u, m) in self.moduli.iter().enumerate() {
                out[u] = m.neg(out[u]);
            }
        }
        out
    }

    pub fn scalar_mul(&self, a: &Scalar, b: &Scalar) -> Scalar {
        let mut out = [0; MAX_PRIMES];
        for (u, m) in self.moduli.iter().enumerate() {
            out[u] = m.mul(a[u], b[u]);
        }
        out
    }

    pub fn scalar_add(&self, a: &Scalar, b: &Scalar) -> Scalar {
        let mut out = [0; MAX_PRIMES];
        for (u, m) in self.moduli.iter().enumerate() {
            out[u] = m.add(a[u], b[u]);
        }
        out
    }

    #[inline]
    pub fn add(&self, a: &H, b: &H) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            for i in 0..D {
                out.0[u][i] = m.add(a.0[u][i], b.0[u][i]);
            }
        }
        out
    }

    #[inline]
    pub fn sub(&self, a: &H, b: &H) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            for i in 0..D {
                out.0[u][i] = m.sub(a.0[u][i], b.0[u][i]);
            }
        }
        out
    }

    #[inline]
    pub fn neg(&self, a: &H) -> H {
        self.sub(&H::ZERO, a)
    }

    #[inline]
    pub fn add_assign(&self, a: &mut H, b: &H) {
        *a = self.add(a, b);
    }

    /// One field product: schoolbook, the high half folded with `X^4 = c`.
    #[inline(always)]
    pub fn mul_at(m: &Modulus, c: u64, a: &[u64; D], b: &[u64; D]) -> [u64; D] {
        let mut wide = [0u128; 2 * D - 1];
        for i in 0..D {
            for j in 0..D {
                wide[i + j] += u128::from(a[i]) * u128::from(b[j]);
            }
        }
        let mut out = [0u64; D];
        for k in 0..D {
            let low = m.reduce_u128(wide[k]);
            out[k] = if k + D < 2 * D - 1 {
                let high = m.reduce_u128(wide[k + D]);
                m.add(low, m.mul(high, c))
            } else {
                low
            };
        }
        out
    }

    #[inline]
    pub fn mul(&self, a: &H, b: &H) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            out.0[u] = Self::mul_at(m, self.c[u], &a.0[u], &b.0[u]);
        }
        out
    }

    pub fn square(&self, a: &H) -> H {
        self.mul(a, a)
    }

    /// `a` times a constant of `Z_q`.
    #[inline]
    pub fn mul_scalar(&self, a: &H, s: &Scalar) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            for i in 0..D {
                out.0[u][i] = m.mul(a.0[u][i], s[u]);
            }
        }
        out
    }

    /// `a` times a small signed integer.
    #[inline]
    pub fn mul_small(&self, a: &H, k: i64) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            let s = m.reduce_i64(k);
            for i in 0..D {
                out.0[u][i] = m.mul(a.0[u][i], s);
            }
        }
        out
    }

    pub fn double(&self, a: &H) -> H {
        self.add(a, a)
    }

    pub fn halve(&self, a: &H) -> H {
        self.mul_scalar(a, &self.inv2)
    }

    pub fn pow(&self, base: &H, mut exp: u64) -> H {
        let (mut acc, mut base) = (self.one(), *base);
        while exp > 0 {
            if exp & 1 == 1 {
                acc = self.mul(&acc, &base);
            }
            base = self.square(&base);
            exp >>= 1;
        }
        acc
    }

    /// A uniform element drawn from the transcript.
    pub fn sample<T: Transcript>(&self, transcript: &mut T) -> H {
        let mut out = H::ZERO;
        for (u, m) in self.moduli.iter().enumerate() {
            for i in 0..D {
                out.0[u][i] =
                    bitz::prime_sampling::sample_residue(transcript, u128::from(m.p)) as u64;
            }
        }
        out
    }

    pub fn sample_vec<T: Transcript>(&self, transcript: &mut T, len: usize) -> Vec<H> {
        (0..len).map(|_| self.sample(transcript)).collect()
    }

    /// The bytes of one residue of prime `u` on the wire.
    pub fn residue_bytes(&self, u: usize) -> usize {
        (self.moduli[u].bits() as usize).div_ceil(8)
    }

    /// The bytes of one element on the wire.
    pub fn element_bytes(&self) -> usize {
        (0..self.primes()).map(|u| D * self.residue_bytes(u)).sum()
    }

    pub fn write(&self, a: &H, out: &mut Vec<u8>) {
        for u in 0..self.primes() {
            let width = self.residue_bytes(u);
            for i in 0..D {
                out.extend_from_slice(&a.0[u][i].to_le_bytes()[..width]);
            }
        }
    }

    /// Reads one element, rejecting a non-canonical residue.
    pub fn read(&self, bytes: &mut &[u8]) -> Option<H> {
        let mut out = H::ZERO;
        for u in 0..self.primes() {
            let width = self.residue_bytes(u);
            for i in 0..D {
                if bytes.len() < width {
                    return None;
                }
                let mut word = [0u8; 8];
                word[..width].copy_from_slice(&bytes[..width]);
                *bytes = &bytes[width..];
                let value = u64::from_le_bytes(word);
                if value >= self.moduli[u].p {
                    return None;
                }
                out.0[u][i] = value;
            }
        }
        Some(out)
    }

    pub fn absorb<T: Transcript>(&self, transcript: &mut T, values: &[H]) {
        let mut bytes = Vec::with_capacity(values.len() * self.element_bytes());
        for value in values {
            self.write(value, &mut bytes);
        }
        transcript.absorb_slice(&bytes);
    }

    /// `eq(point, j)` for `j < 2^len`, index bit `t` of `j` paired with
    /// `point[t]`.
    pub fn eq_table(&self, point: &[H]) -> Vec<H> {
        let mut table = vec![self.one()];
        for r in point {
            let len = table.len();
            let mut next = vec![H::ZERO; 2 * len];
            for (j, value) in table.iter().enumerate() {
                let high = self.mul(value, r);
                next[j] = self.sub(value, &high);
                next[j + len] = high;
            }
            table = next;
        }
        table
    }

    /// `eq(a, b) = ∏_t (a_t b_t + (1 − a_t)(1 − b_t))`.
    pub fn eq_points(&self, a: &[H], b: &[H]) -> H {
        assert_eq!(a.len(), b.len());
        let one = self.one();
        let mut acc = one;
        for (x, y) in a.iter().zip(b) {
            let xy = self.mul(x, y);
            // xy + (1 − x)(1 − y) = 1 − x − y + 2xy
            let term = self.add(&self.sub(&self.sub(&one, x), y), &self.double(&xy));
            acc = self.mul(&acc, &term);
        }
        acc
    }

    /// The multilinear extension of `table` (zero-padded to `2^point.len()`)
    /// at `point`.
    pub fn mle(&self, table: &[H], point: &[H]) -> H {
        assert!(table.len() <= 1 << point.len());
        let mut current: Vec<H> = table.to_vec();
        for r in point {
            let half = current.len().div_ceil(2);
            let mut next = Vec::with_capacity(half);
            for i in 0..half {
                let low = current[2 * i];
                let high = if 2 * i + 1 < current.len() { current[2 * i + 1] } else { H::ZERO };
                next.push(self.add(&low, &self.mul(r, &self.sub(&high, &low))));
            }
            current = next;
            if current.is_empty() {
                return H::ZERO;
            }
        }
        if current.len() == 1 { current[0] } else { H::ZERO }
    }

    /// The value at `x` of the polynomial of degree at most `evals.len() − 1`
    /// with the given values at `0, 1, …` (two to four nodes).
    pub fn interpolate(&self, evals: &[H], x: &H) -> H {
        match evals.len() {
            2 => {
                // e0 + x (e1 − e0)
                self.add(&evals[0], &self.mul(x, &self.sub(&evals[1], &evals[0])))
            }
            3 => {
                // Newton form on 0, 1, 2.
                let d1 = self.sub(&evals[1], &evals[0]);
                let d2 = self.sub(&evals[2], &evals[1]);
                let dd = self.halve(&self.sub(&d2, &d1));
                let x1 = self.sub(x, &self.one());
                let inner = self.add(&d1, &self.mul(&x1, &dd));
                self.add(&evals[0], &self.mul(x, &inner))
            }
            4 => {
                // Newton form on 0, 1, 2, 3.
                let d1 = self.sub(&evals[1], &evals[0]);
                let d2 = self.sub(&evals[2], &evals[1]);
                let d3 = self.sub(&evals[3], &evals[2]);
                let dd1 = self.halve(&self.sub(&d2, &d1));
                let dd2 = self.halve(&self.sub(&d3, &d2));
                let ddd = self.mul_scalar(&self.sub(&self.double(&dd2), &self.double(&dd1)), &self.inv6);
                let x1 = self.sub(x, &self.one());
                let x2 = self.sub(x, &self.from_u64(2));
                let inner2 = self.add(&dd1, &self.mul(&x2, &ddd));
                let inner1 = self.add(&d1, &self.mul(&x1, &inner2));
                self.add(&evals[0], &self.mul(x, &inner1))
            }
            _ => panic!("unsupported degree"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zq::prime_below;

    fn ring() -> Hq {
        let p0 = prime_below(50.0, 8192, &[]);
        let p1 = prime_below(47.0, 8192, &[p0]);
        let p2 = prime_below(41.0, 8192, &[p0, p1]);
        Hq::new(&[p0, p1, p2])
    }

    fn pseudo(hq: &Hq, seed: u64) -> H {
        let mut out = H::ZERO;
        let mut state = seed.wrapping_mul(0x9e3779b97f4a7c15) | 1;
        for (u, m) in hq.moduli.iter().enumerate() {
            for i in 0..D {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                out.0[u][i] = (state >> 2) % m.p;
            }
        }
        out
    }

    #[test]
    fn ring_axioms_and_the_field_structure() {
        let hq = ring();
        let (a, b, c) = (pseudo(&hq, 1), pseudo(&hq, 2), pseudo(&hq, 3));
        assert_eq!(hq.mul(&a, &b), hq.mul(&b, &a));
        assert_eq!(hq.mul(&hq.mul(&a, &b), &c), hq.mul(&a, &hq.mul(&b, &c)));
        assert_eq!(hq.mul(&a, &hq.add(&b, &c)), hq.add(&hq.mul(&a, &b), &hq.mul(&a, &c)));
        assert_eq!(hq.mul(&a, &hq.one()), a);
        assert_eq!(hq.halve(&hq.double(&a)), a);
        // X^4 = c at every prime.
        let mut x = H::ZERO;
        for u in 0..hq.primes() {
            x.0[u][1] = 1;
        }
        let x4 = hq.pow(&x, 4);
        for u in 0..hq.primes() {
            assert_eq!(x4.0[u], [hq.c[u], 0, 0, 0]);
        }
        // Each component is a field of p^4 elements: a^(p^4 − 1) = 1, by
        // four Frobenius steps.
        for (u, m) in hq.moduli.iter().enumerate() {
            let mut power = a;
            for _ in 0..D {
                power = hq.pow(&power, m.p);
            }
            assert_eq!(power.0[u], a.0[u]);
        }
    }

    #[test]
    fn interpolation_and_extensions() {
        let hq = ring();
        // A cubic through its values at 0..3.
        let coeffs: Vec<H> = (10..14).map(|s| pseudo(&hq, s)).collect();
        let eval = |x: &H| {
            let mut acc = H::ZERO;
            for c in coeffs.iter().rev() {
                acc = hq.add(&hq.mul(&acc, x), c);
            }
            acc
        };
        let nodes: Vec<H> = (0..4).map(|k| eval(&hq.from_u64(k))).collect();
        let x = pseudo(&hq, 77);
        assert_eq!(hq.interpolate(&nodes, &x), eval(&x));
        // Lower degrees.
        let quadratic = [coeffs[0], coeffs[1], coeffs[2], H::ZERO];
        let eval2 = |x: &H| {
            let mut acc = H::ZERO;
            for c in quadratic.iter().rev() {
                acc = hq.add(&hq.mul(&acc, x), c);
            }
            acc
        };
        let nodes2: Vec<H> = (0..3).map(|k| eval2(&hq.from_u64(k))).collect();
        assert_eq!(hq.interpolate(&nodes2, &x), eval2(&x));
        // eq tables and extensions agree.
        let point: Vec<H> = (20..25).map(|s| pseudo(&hq, s)).collect();
        let table: Vec<H> = (0..29).map(|s| pseudo(&hq, 100 + s)).collect();
        let eq = hq.eq_table(&point);
        let mut direct = H::ZERO;
        for (j, value) in table.iter().enumerate() {
            direct = hq.add(&direct, &hq.mul(value, &eq[j]));
        }
        assert_eq!(hq.mle(&table, &point), direct);
        let other: Vec<H> = (30..35).map(|s| pseudo(&hq, s)).collect();
        assert_eq!(hq.eq_points(&point, &other), hq.mle(&hq.eq_table(&other), &point));
        // Serialization.
        let mut bytes = Vec::new();
        hq.write(&x, &mut bytes);
        assert_eq!(bytes.len(), hq.element_bytes());
        let mut slice = bytes.as_slice();
        assert_eq!(hq.read(&mut slice), Some(x));
        assert!(slice.is_empty());
    }
}
