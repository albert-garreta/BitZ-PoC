//! Proof-friendly CKKS over `R_q = Z_q[Y]/(Y^N + 1)` in RNS form: the ring,
//! keys, the real-slot encoding, encryption and decryption. The gates of a
//! circuit (linear layers, squares, key switches, rescales) are evaluated in
//! [`crate::circuit`], which also records the witnesses of the proof.
//!
//! Conventions (the paper's): a ciphertext `(c0, c1)` decrypts as
//! `c0 + c1·s`, a product `(d0, d1, d2)` as `d0 + d1·s + d2·s²`. Key
//! switching at level `l` is BV with the RNS gadget: one digit per prime of
//! `S_l`, the evaluation key `evk_b[i]` (`b ∈ {0, 1}`, `i ∈ S_l`) with
//! `evk_0[i] + evk_1[i]·s = e_i·s² + error` modulo `q_l`.
//!
//! An element of `R_q` is its `U × N` residues, prime-major, in coefficient
//! form unless said otherwise; an element of level `l` is zero at the primes
//! outside `S_l`.

use crate::params::Params;
use crate::zq::{Modulus, Ntt};

/// A deterministic stream of pseudo-random words (BLAKE3 in XOF mode).
pub struct Prng {
    reader: blake3::OutputReader,
}

impl Prng {
    pub fn new(seed: u64, domain: &str) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("vcryptonets/prng/v1");
        hasher.update(&seed.to_le_bytes());
        hasher.update(domain.as_bytes());
        Self { reader: hasher.finalize_xof() }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        self.reader.fill(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    /// Uniform in `[0, bound)`, by rejection.
    pub fn below(&mut self, bound: u64) -> u64 {
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let value = self.next_u64();
            if value < zone {
                return value % bound;
            }
        }
    }

    /// Uniform in `(0, 1)`.
    pub fn unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    /// Uniform in `{−1, 0, 1}`.
    pub fn ternary(&mut self) -> i64 {
        self.below(3) as i64 - 1
    }

    /// A rounded normal variable of standard deviation `sigma`.
    pub fn gaussian(&mut self, sigma: f64) -> i64 {
        let (u, v) = (self.unit(), self.unit());
        ((-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos() * sigma).round() as i64
    }
}

/// Garner's mixed-radix reconstruction over a list of primes whose product is
/// below `2^127`.
#[derive(Clone, Debug)]
pub struct Crt {
    pub moduli: Vec<Modulus>,
    /// `(p_0 ⋯ p_{k−1})^{-1} mod p_k`.
    inverses: Vec<u64>,
    /// `p_0 ⋯ p_{k−1}`.
    partial: Vec<u128>,
    pub product: u128,
}

impl Crt {
    pub fn new(primes: &[u64]) -> Self {
        let moduli: Vec<Modulus> = primes.iter().map(|&p| Modulus::new(p)).collect();
        let (mut inverses, mut partial) = (Vec::new(), Vec::new());
        let mut product = 1u128;
        for m in &moduli {
            partial.push(product);
            inverses.push(if product == 1 { 1 } else { m.inv(m.reduce_u128(product)) });
            product = product.checked_mul(u128::from(m.p)).expect("a product below 2^128");
        }
        assert!(product >> 127 == 0);
        Self { moduli, inverses, partial, product }
    }

    /// The integer in `[0, product)` with the given residues.
    #[inline]
    pub fn lift(&self, residues: &[u64]) -> u128 {
        debug_assert_eq!(residues.len(), self.moduli.len());
        let mut value = u128::from(residues[0]);
        for k in 1..self.moduli.len() {
            let m = &self.moduli[k];
            let current = m.reduce_u128(value);
            let digit = m.mul(m.sub(residues[k], current), self.inverses[k]);
            value += self.partial[k] * u128::from(digit);
        }
        value
    }

    /// The integer in `(−product/2, product/2]` with the given residues.
    #[inline]
    pub fn lift_centered(&self, residues: &[u64]) -> i128 {
        let value = self.lift(residues);
        if value > self.product / 2 {
            value as i128 - self.product as i128
        } else {
            value as i128
        }
    }
}

/// The ring `R_q`: the degree and one pair of transforms per prime.
#[derive(Clone, Debug)]
pub struct Ring {
    pub n: usize,
    pub ntts: Vec<Ntt>,
}

impl Ring {
    pub fn new(n: usize, primes: &[u64]) -> Self {
        Self { n, ntts: primes.iter().map(|&p| Ntt::new(p, n)).collect() }
    }

    pub fn primes(&self) -> usize {
        self.ntts.len()
    }

    pub fn modulus(&self, u: usize) -> &Modulus {
        &self.ntts[u].modulus
    }

    /// The length of one element.
    pub fn len(&self) -> usize {
        self.primes() * self.n
    }

    /// The residues of a signed integer polynomial at the primes of `set`.
    pub fn from_signed(&self, coeffs: &[i64], set: &[usize]) -> Vec<u64> {
        let mut out = vec![0u64; self.len()];
        for &u in set {
            let m = self.modulus(u);
            for (slot, &c) in out[u * self.n..(u + 1) * self.n].iter_mut().zip(coeffs) {
                *slot = m.reduce_i64(c);
            }
        }
        out
    }

    /// `a·b` in `R_q` at the primes of `set` (both in coefficient form).
    pub fn mul(&self, a: &[u64], b: &[u64], set: &[usize]) -> Vec<u64> {
        let n = self.n;
        let mut out = vec![0u64; self.len()];
        for &u in set {
            let ntt = &self.ntts[u];
            let mut x = a[u * n..(u + 1) * n].to_vec();
            let mut y = b[u * n..(u + 1) * n].to_vec();
            ntt.forward(&mut x);
            ntt.forward(&mut y);
            for (p, q) in x.iter_mut().zip(&y) {
                *p = ntt.modulus.mul(*p, *q);
            }
            ntt.inverse(&mut x);
            out[u * n..(u + 1) * n].copy_from_slice(&x);
        }
        out
    }

    pub fn add_assign(&self, a: &mut [u64], b: &[u64]) {
        let n = self.n;
        for u in 0..self.primes() {
            let m = self.modulus(u);
            for (x, &y) in a[u * n..(u + 1) * n].iter_mut().zip(&b[u * n..(u + 1) * n]) {
                *x = m.add(*x, y);
            }
        }
    }
}

/// An in-place complex FFT of power-of-two length, `sign = −1` for the
/// forward kernel `exp(−2πi jk/n)` and `+1` for the conjugate one
/// (unnormalized).
pub fn fft(re: &mut [f64], im: &mut [f64], sign: f64) {
    let n = re.len();
    assert!(n.is_power_of_two() && im.len() == n);
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = if bits == 0 { 0 } else { i.reverse_bits() >> (usize::BITS - bits) };
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = sign * 2.0 * std::f64::consts::PI / len as f64;
        let half = len / 2;
        let roots: Vec<(f64, f64)> =
            (0..half).map(|k| ((angle * k as f64).cos(), (angle * k as f64).sin())).collect();
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let (wr, wi) = roots[k];
                let (a, b) = (start + k, start + k + half);
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// The real-slot encoding: slot `j` is the value of the plaintext polynomial
/// at `ζ^(5^j)`, `ζ = exp(2πi/2N)`, for `j < N/2`.
#[derive(Clone, Debug)]
pub struct Encoder {
    pub n: usize,
    /// `5^j mod 2N`.
    positions: Vec<usize>,
}

impl Encoder {
    pub fn new(n: usize) -> Self {
        let mut positions = Vec::with_capacity(n / 2);
        let mut power = 1usize;
        for _ in 0..n / 2 {
            positions.push(power);
            power = power * 5 % (2 * n);
        }
        Self { n, positions }
    }

    pub fn slots(&self) -> usize {
        self.n / 2
    }

    /// Real slot values (at most `N/2`) to integer coefficients at scale
    /// `2^log_scale`.
    pub fn encode(&self, values: &[f64], log_scale: f64) -> Vec<i64> {
        assert!(values.len() <= self.slots());
        let (mut re, mut im) = (vec![0.0; 2 * self.n], vec![0.0; 2 * self.n]);
        for (&position, &value) in self.positions.iter().zip(values) {
            re[position] = value;
        }
        fft(&mut re, &mut im, -1.0);
        let scale = 2f64.powf(log_scale) * 2.0 / self.n as f64;
        re[..self.n].iter().map(|&x| (x * scale).round() as i64).collect()
    }

    /// Coefficients (as floats) at scale `2^log_scale` to the first `count`
    /// slot values.
    pub fn decode(&self, coeffs: &[f64], log_scale: f64, count: usize) -> Vec<f64> {
        assert_eq!(coeffs.len(), self.n);
        let (mut re, mut im) = (vec![0.0; 2 * self.n], vec![0.0; 2 * self.n]);
        re[..self.n].copy_from_slice(coeffs);
        fft(&mut re, &mut im, 1.0);
        let scale = 2f64.powf(-log_scale);
        self.positions[..count].iter().map(|&position| re[position] * scale).collect()
    }
}

/// The evaluation key of one key-switching level, in coefficient form:
/// `key[b][k]` for the `k`-th prime of `S_l`.
#[derive(Clone, Debug)]
pub struct EvaluationKey {
    pub key: [Vec<Vec<u64>>; 2],
}

/// What the evaluator, the prover and the verifier share.
#[derive(Clone, Debug)]
pub struct PublicKeys {
    /// One key per level with a key switch (`l < L − 1`).
    pub evk: Vec<EvaluationKey>,
}

impl PublicKeys {
    /// A digest of the keys (they are part of the statement).
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key("vcryptonets/evk/v1");
        for level in &self.evk {
            for component in &level.key {
                for poly in component {
                    hasher.update(bytes_of(poly));
                }
            }
        }
        *hasher.finalize().as_bytes()
    }
}

/// The words of a residue array as bytes (little-endian hosts only, which is
/// every target this crate builds for).
pub fn bytes_of(words: &[u64]) -> &[u8] {
    #[cfg(not(target_endian = "little"))]
    compile_error!("little-endian targets only");
    // SAFETY: a `u64` slice is valid as bytes of eight times the length.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), std::mem::size_of_val(words)) }
}

/// The scheme at a parameter set, with a secret key.
pub struct Scheme {
    pub params: Params,
    pub ring: Ring,
    pub encoder: Encoder,
    /// The ternary secret.
    secret: Vec<i64>,
    pub public: PublicKeys,
    seed: u64,
    encryptions: u64,
}

impl Scheme {
    /// Generates the secret and one evaluation key per key-switching level.
    pub fn keygen(params: Params, seed: u64) -> Self {
        let ring = Ring::new(params.n, &params.primes);
        let n = params.n;
        let mut rng = Prng::new(seed, "secret");
        let secret: Vec<i64> = (0..n).map(|_| rng.ternary()).collect();
        let all: Vec<usize> = (0..params.num_primes()).collect();
        let s = ring.from_signed(&secret, &all);
        let s2 = ring.mul(&s, &s, &all);
        let mut evk = Vec::new();
        for level in 0..params.num_levels() - 1 {
            let set = &params.levels[level];
            let mut rng = Prng::new(seed, &format!("evk/{level}"));
            let (mut key0, mut key1) = (Vec::new(), Vec::new());
            for &prime in set {
                // a uniform, e small: evk_1 = a, evk_0 = −a·s + e + e_i·s².
                let mut a = vec![0u64; ring.len()];
                for &u in set {
                    let p = ring.modulus(u).p;
                    for slot in a[u * n..(u + 1) * n].iter_mut() {
                        *slot = rng.below(p);
                    }
                }
                let error: Vec<i64> = (0..n).map(|_| rng.gaussian(params.sigma)).collect();
                let mut b = ring.from_signed(&error, set);
                let product = ring.mul(&a, &s, set);
                for &u in set {
                    let m = ring.modulus(u);
                    for k in u * n..(u + 1) * n {
                        b[k] = m.sub(b[k], product[k]);
                        if u == prime {
                            b[k] = m.add(b[k], s2[k]);
                        }
                    }
                }
                key0.push(b);
                key1.push(a);
            }
            evk.push(EvaluationKey { key: [key0, key1] });
        }
        Self {
            encoder: Encoder::new(n),
            params,
            ring,
            secret,
            public: PublicKeys { evk },
            seed,
            encryptions: 0,
        }
    }

    /// Encrypts integer coefficients at level 0: `2 × U × N` residues.
    pub fn encrypt(&mut self, coeffs: &[i64]) -> Vec<u64> {
        let counter = self.encryptions;
        self.encryptions += 1;
        self.encrypt_at(coeffs, counter | 1 << 63)
    }

    /// As [`Self::encrypt`], with the randomness derived from `counter` (one
    /// counter per plaintext).
    pub fn encrypt_at(&self, coeffs: &[i64], counter: u64) -> Vec<u64> {
        let (n, len) = (self.params.n, self.ring.len());
        let set = self.params.levels[0].clone();
        let mut rng = Prng::new(self.seed, &format!("encrypt/{counter}"));
        let mut c1 = vec![0u64; len];
        for &u in &set {
            let p = self.ring.modulus(u).p;
            for slot in c1[u * n..(u + 1) * n].iter_mut() {
                *slot = rng.below(p);
            }
        }
        let noisy: Vec<i64> =
            coeffs.iter().map(|&c| c + rng.gaussian(self.params.sigma)).collect();
        let mut c0 = self.ring.from_signed(&noisy, &set);
        let s = self.ring.from_signed(&self.secret, &set);
        let product = self.ring.mul(&c1, &s, &set);
        for &u in &set {
            let m = self.ring.modulus(u);
            for k in u * n..(u + 1) * n {
                c0[k] = m.sub(c0[k], product[k]);
            }
        }
        c0.extend_from_slice(&c1);
        c0
    }

    /// Decrypts a ciphertext of two or three components at `level` to its
    /// centered integer coefficients, as floats.
    pub fn decrypt(&self, ct: &[u64], level: usize) -> Vec<f64> {
        let (n, len) = (self.params.n, self.ring.len());
        let set = &self.params.levels[level];
        let components = ct.len() / len;
        assert!(components == 2 || components == 3);
        let s = self.ring.from_signed(&self.secret, set);
        let mut message = ct[..len].to_vec();
        self.ring.add_assign(&mut message, &self.ring.mul(&ct[len..2 * len], &s, set));
        if components == 3 {
            let s2 = self.ring.mul(&s, &s, set);
            self.ring.add_assign(&mut message, &self.ring.mul(&ct[2 * len..], &s2, set));
        }
        let primes: Vec<u64> = set.iter().map(|&u| self.params.primes[u]).collect();
        let crt = Crt::new(&primes);
        let mut residues = vec![0u64; set.len()];
        (0..n)
            .map(|k| {
                for (slot, &u) in residues.iter_mut().zip(set) {
                    *slot = message[u * n + k];
                }
                crt.lift_centered(&residues) as f64
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{Rescale, Sizing, choose};

    fn small_params(n: usize) -> Params {
        let mut sizing = Sizing::new(vec![0.16, 0.23, 0.22], vec![4.0, 20.0, 30.0], 27.5, vec![17.0]);
        sizing.n = n;
        sizing.rescale = Rescale::Standard;
        choose(&sizing).unwrap()
    }

    #[test]
    fn garner_reconstructs() {
        let params = small_params(1024);
        let crt = Crt::new(&params.primes);
        let value = 0x1234_5678_9abc_def0_1122_3344u128 % crt.product;
        let residues: Vec<u64> =
            params.primes.iter().map(|&p| (value % u128::from(p)) as u64).collect();
        assert_eq!(crt.lift(&residues), value);
        let negative: Vec<u64> =
            params.primes.iter().map(|&p| ((crt.product - 5) % u128::from(p)) as u64).collect();
        assert_eq!(crt.lift_centered(&negative), -5);
    }

    #[test]
    fn encoding_round_trips() {
        let encoder = Encoder::new(256);
        let values: Vec<f64> = (0..128).map(|j| ((j * 37 % 101) as f64) / 101.0 - 0.3).collect();
        let coeffs = encoder.encode(&values, 30.0);
        let floats: Vec<f64> = coeffs.iter().map(|&c| c as f64).collect();
        let decoded = encoder.decode(&floats, 30.0, 128);
        for (a, b) in values.iter().zip(&decoded) {
            assert!((a - b).abs() < 1e-6, "{a} {b}");
        }
        // The encoding is multiplicative: the negacyclic square of the
        // coefficients decodes to the squares of the slots.
        let n = 256;
        let mut square = vec![0f64; n];
        for i in 0..n {
            for j in 0..n {
                let term = floats[i] * floats[j];
                if i + j < n {
                    square[i + j] += term;
                } else {
                    square[i + j - n] -= term;
                }
            }
        }
        let decoded = encoder.decode(&square, 60.0, 128);
        for (a, b) in values.iter().zip(&decoded) {
            assert!((a * a - b).abs() < 1e-6, "{} {b}", a * a);
        }
    }

    #[test]
    fn encryption_decrypts_and_the_key_switching_identity_holds() {
        let params = small_params(1024);
        let n = params.n;
        let mut scheme = Scheme::keygen(params, 11);
        let values: Vec<f64> = (0..n / 2).map(|j| (j % 17) as f64 / 17.0).collect();
        let coeffs = scheme.encoder.encode(&values, scheme.params.delta_in);
        let ct = scheme.encrypt(&coeffs);
        let message = scheme.decrypt(&ct, 0);
        let decoded = scheme.encoder.decode(&message, scheme.params.delta_in, n / 2);
        for (a, b) in values.iter().zip(&decoded) {
            assert!((a - b).abs() < 1e-4, "{a} {b}");
        }
        // evk_0[i] + evk_1[i]·s − e_i·s² is small at every prime of S_0.
        let set = scheme.params.levels[0].clone();
        let ring = &scheme.ring;
        let s = ring.from_signed(&scheme.secret, &set);
        let s2 = ring.mul(&s, &s, &set);
        for (k, &prime) in set.iter().enumerate() {
            let mut value = scheme.public.evk[0].key[0][k].clone();
            ring.add_assign(&mut value, &ring.mul(&scheme.public.evk[0].key[1][k], &s, &set));
            for &u in &set {
                let m = ring.modulus(u);
                for j in 0..n {
                    let mut x = value[u * n + j];
                    if u == prime {
                        x = m.sub(x, s2[u * n + j]);
                    }
                    let centered = if x > m.p / 2 { m.p - x } else { x };
                    assert!(centered < 64, "error {centered}");
                }
            }
        }
    }
}
