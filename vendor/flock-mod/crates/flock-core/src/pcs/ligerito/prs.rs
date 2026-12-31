//! Guruswami–Zheng projected Reed–Solomon codes, §§2.2, 4.3, Eq. (14).
//! The parent code evaluates on the x coordinates of a cyclic coset.
//! Adjacent windows overlap, wrap around, and use the same public weights
//! in every lane. The verifier regenerates only the windows it queries.

use super::{Gf128 as F, build_eq_table, ceil_log2};
use rayon::prelude::*;

pub const DOMAIN: &[u8] = b"flock/beep-prs/elliptic/w8/f128/v1";
pub const WIDTH: usize = 8;

/// Integer overestimate of the setup failure bound in Theorem 4.5.
/// For t=k+d make each of the w terms at most 2^-164. In the first
/// term bound binom(n,t) by 2^n, in the others round log₂ upward.
/// Return the *number* of correctable errors, rounded down.
pub fn radius(log_k: usize, log_rate: usize) -> Option<usize> {
    let log_n = log_k.checked_add(log_rate)?;
    if !(5..log_n).contains(&log_k) || log_n > 30 {
        return None;
    }
    let (n, k, w) = (1u64 << log_n, 1u64 << log_k, WIDTH as u64);
    let mut d = (n + k + 164).div_ceil(127);
    for r in 2..=w {
        let exponent = (w + 1) * n
            + 1
            + r * (k - r) * ceil_log2(r as usize) as u64
            + n * ceil_log2(r as usize + 1) as u64
            + 128 * r * (w - r);
        d = d.max((exponent + 164).div_ceil(128 * r));
    }
    let errors = (w * (n - k) / (w + 1)).checked_sub(d)?;
    (errors > 0).then_some(errors as usize)
}

// y² + xy = x³ + B over the 32-bit subfield. P has order 2^32
// (checked below). For n <= 2^30 the coset P + <(2^32/n)P> is disjoint
// from its negative. Work only with x coordinates, represented as X/Z.
const B: F = F::new(0x7d46e14ef757c936, 0x6ccbc81dcfeccc3c);
const PX: F = F::new(0x37e6cb31461391d4, 0x21d1afd310851b96);

#[derive(Clone, Copy)]
struct Xz(F, F);

impl Xz {
    fn double(self) -> Self {
        let Self(x, z) = self;
        Self(
            x.square().square() + B * z.square().square(),
            (x * z).square(),
        )
    }

    // x(A+C) = x(A-C) + x(A)x(C)/(x(A)+x(C))².
    fn add(self, other: Self, difference: Self) -> Self {
        let a = self.0 * other.1;
        let b = other.0 * self.1;
        let den = (a + b).square();
        Self(
            difference.0 * den + difference.1 * a * b,
            difference.1 * den,
        )
    }

    fn multiple(m: u64) -> Self {
        let p = Self(PX, F::ONE);
        let (mut a, mut b) = (p, p.double());
        for shift in (0..m.ilog2()).rev() {
            let sum = a.add(b, p);
            (a, b) = if m >> shift & 1 == 0 {
                (a.double(), sum)
            } else {
                (sum, b.double())
            };
        }
        a
    }
}

fn batch_inverse(values: &mut [F]) {
    let mut product = F::ONE;
    let mut prefixes = Vec::with_capacity(values.len());
    for &v in values.iter() {
        prefixes.push(product);
        product *= v;
    }
    assert_ne!(product, F::ZERO);
    let mut inverse = product.inverse_or_zero();
    for (x, prefix) in values.iter_mut().zip(prefixes).rev() {
        let old = *x;
        *x = inverse * prefix;
        inverse *= old;
    }
}

/// Generate consecutive points starting at each requested position.
/// Two scalar multiplications per window, then differential additions.
/// One batch inversion converts all coordinates back to affine form.
fn windows(log_n: usize, starts: &[usize], width: usize) -> Vec<F> {
    let step = 1u64 << (32 - log_n);
    let g = Xz::multiple(step);
    let mut xs = Vec::with_capacity(starts.len() * width);
    let mut zs = Vec::with_capacity(xs.capacity());
    for &start in starts {
        let i = 1 + start as u64 * step;
        let mut a = Xz::multiple(i);
        let mut b = Xz::multiple(i + step);
        for _ in 0..width {
            xs.push(a.0);
            zs.push(a.1);
            (a, b) = (b, b.add(g, a));
        }
    }
    batch_inverse(&mut zs);
    for (x, z) in xs.iter_mut().zip(zs) {
        *x *= z;
    }
    xs
}

/// The first coefficient is one. Model the remaining public coefficients
/// as independent uniform field elements (random-oracle setup assumption).
/// Neither the witness nor the proof can select the code.
fn weights(log_k: usize, log_n: usize, row: usize) -> [F; WIDTH] {
    let mut h = blake3::Hasher::new();
    h.update(DOMAIN);
    h.update(&[log_k as u8, log_n as u8]);
    h.update(&(row as u64).to_le_bytes());
    let mut bytes = [0; 16 * (WIDTH - 1)];
    h.finalize_xof().fill(&mut bytes);
    let mut w = [F::ONE; WIDTH];
    for (slot, chunk) in w[1..].iter_mut().zip(bytes.chunks_exact(16)) {
        *slot = F::from_bytes(chunk.try_into().unwrap());
    }
    w
}

/// Use the (1,X) basis in the first recursion of §2.2. At depth i the
/// two children have coefficients 1,x_i and common factor x_i^(k/2^(i+1)-1).
/// The product of these common factors is accumulated by Horner's rule.
fn scale(xs: impl Iterator<Item = F>) -> F {
    let (mut lambda, mut product) = (F::ONE, F::ONE);
    for x in xs {
        lambda = lambda.square() * product;
        product *= x;
    }
    lambda
}

struct Parent {
    layers: Vec<Vec<F>>,
    scales: Vec<F>,
}

impl Parent {
    fn new(log_k: usize, log_n: usize) -> Self {
        let n = 1 << log_n;
        let mut layers = vec![windows(log_n, &[0], n)];
        while layers.len() < log_k {
            let xs = layers.last().unwrap();
            let (left, right) = xs.split_at(xs.len() / 2);
            // The paired roots have sum ψ_i(x) = x + sqrt(B_i)/x.
            layers.push(left.iter().zip(right).map(|(&a, &b)| a + b).collect());
        }
        let scales = (0..n)
            .into_par_iter()
            .map(|j| scale(layers.iter().map(|xs| xs[j % xs.len()])))
            .collect();
        Self { layers, scales }
    }

    // In each layer the low i coefficient bits are still unresolved.
    // The high bits index points in D_i. Lane bits always come first.
    fn eval(&self, message: &[F], lanes: usize) -> Vec<F> {
        let mut values = message.repeat(self.scales.len() * lanes / message.len());
        let mut next = vec![F::ZERO; values.len()];
        for (i, xs) in self.layers.iter().enumerate().rev() {
            let stride = lanes << i;
            next.par_chunks_mut(stride)
                .enumerate()
                .for_each(|(j, dst)| {
                    let base = (j % (xs.len() / 2)) * 2 * stride;
                    let (a, b) = values[base..base + 2 * stride].split_at(stride);
                    for ((y, &a), &b) in dst.iter_mut().zip(a).zip(b) {
                        *y = a + xs[j] * b;
                    }
                });
            std::mem::swap(&mut values, &mut next);
        }
        for (row, &lambda) in values.chunks_mut(lanes).zip(&self.scales) {
            for y in row {
                *y *= lambda;
            }
        }
        values
    }

    // Apply the transpose of eval in reverse order, ending with the
    // transpose of message.repeat (sum the copies).
    fn transpose(&self, mut values: Vec<F>) -> Vec<F> {
        for (y, &lambda) in values.iter_mut().zip(&self.scales) {
            *y *= lambda;
        }
        let mut next = vec![F::ZERO; values.len()];
        for (i, xs) in self.layers.iter().enumerate() {
            let stride = 1 << i;
            let (left, right) = values.split_at(values.len() / 2);
            for (j, dst) in next.chunks_mut(2 * stride).enumerate() {
                let (a, b) = dst.split_at_mut(stride);
                for t in 0..stride {
                    let u = left[j * stride + t];
                    let v = right[j * stride + t];
                    a[t] = u + v;
                    b[t] = xs[j] * u + xs[j + xs.len() / 2] * v;
                }
            }
            std::mem::swap(&mut values, &mut next);
        }
        let mut message = vec![F::ZERO; 1 << self.layers.len()];
        for block in values.chunks(message.len()) {
            for (slot, &x) in message.iter_mut().zip(block) {
                *slot += x;
            }
        }
        message
    }
}

pub(in crate::pcs) fn encode(message: &[F], log_k: usize, log_rate: usize) -> Vec<F> {
    assert!(radius(log_k, log_rate).is_some());
    let log_n = log_k + log_rate;
    let n = 1 << log_n;
    let lanes = message.len() >> log_k;
    assert!(lanes.is_power_of_two() && message.len() == lanes << log_k);
    let parent = Parent::new(log_k, log_n).eval(message, lanes);
    let mut out = vec![F::ZERO; n * lanes];
    out.par_chunks_mut(lanes).enumerate().for_each(|(j, dst)| {
        for (u, w) in weights(log_k, log_n, j).into_iter().enumerate() {
            let base = ((j + u) % n) * lanes;
            for (y, &x) in dst.iter_mut().zip(&parent[base..base + lanes]) {
                *y += w * x;
            }
        }
    });
    out
}

/// Transpose the projection and then the elliptic FFT for the prover.
pub(super) fn basis(log_k: usize, log_rate: usize, queries: &[usize], alpha: &[F]) -> Vec<F> {
    let log_n = log_k + log_rate;
    let n = 1 << log_n;
    let mut v = vec![F::ZERO; n];
    for (&j, a) in queries.iter().zip(build_eq_table(alpha)) {
        for (u, w) in weights(log_k, log_n, j).into_iter().enumerate() {
            v[(j + u) % n] += a * w;
        }
    }
    Parent::new(log_k, log_n).transpose(v)
}

/// Evaluate just the queried generator rows, folded at the fixed prefix.
/// Independent of the block length except for the logarithmic FFT depth.
pub(super) fn residual(
    log_k: usize,
    log_rate: usize,
    queries: &[usize],
    alpha: &[F],
    fixed: &[F],
) -> Vec<F> {
    let log_n = log_k + log_rate;
    let mut xs = windows(log_n, queries, WIDTH);
    let mut layers = Vec::with_capacity(log_k);
    let mut beta = B;
    for _ in 1..log_k {
        beta = beta.square_n(31); // square root in the 32-bit subfield
        let mut inverses = xs.clone();
        batch_inverse(&mut inverses);
        layers.push(xs);
        xs = inverses;
        for (x, &old) in xs.iter_mut().zip(layers.last().unwrap()) {
            *x = old + beta * *x;
        }
    }
    layers.push(xs);
    let mut out = vec![F::ZERO; 1 << (log_k - fixed.len())];
    let mut row = vec![F::ZERO; out.len()];
    for (i, (&j, a)) in queries.iter().zip(build_eq_table(alpha)).enumerate() {
        for (u, w) in weights(log_k, log_n, j).into_iter().enumerate() {
            let index = i * WIDTH + u;
            let mut factor = a * w * scale(layers.iter().map(|xs| xs[index]));
            for (xs, &r) in layers.iter().zip(fixed) {
                factor *= F::ONE + r * (F::ONE + xs[index]);
            }
            row[0] = factor;
            for (bit, xs) in layers[fixed.len()..].iter().enumerate() {
                for t in 0..1 << bit {
                    row[t + (1 << bit)] = row[t] * xs[index];
                }
            }
            for (slot, &x) in out.iter_mut().zip(&row) {
                *slot += x;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::partial_eval_lsb;
    use super::*;

    #[test]
    fn generator_and_orbit() {
        assert_eq!(B.square_n(32), B);
        assert_eq!(PX.square_n(32), PX);
        // Solvability of z² + z = x + B/x², z=y/x.
        let c = PX + B / PX.square();
        assert_eq!((0..32).fold(F::ZERO, |t, _| t.square() + c), F::ZERO);
        let mut x = PX;
        for _ in 0..31 {
            assert_ne!(x, F::ZERO);
            x = x.square() + B / x.square();
        }
        assert_eq!(x, F::ZERO); // the nonidentity point of order two
        for log_n in [6, 9] {
            let n = 1 << log_n;
            let xs = windows(log_n, &[0], n + WIDTH);
            assert_eq!(xs[n..], xs[..WIDTH]);
            let mut seen = std::collections::HashSet::new();
            for (j, x) in xs[..n].iter().enumerate() {
                assert!(seen.insert(x.to_bytes()));
                let Xz(a, b) = Xz::multiple(1 + ((j as u64) << (32 - log_n)));
                assert_eq!(*x * b, a);
            }
        }
    }

    // Evaluate the unscaled polynomial recursion directly, including every
    // denominator-clearing factor. No transform or Horner scaling here.
    fn direct(f: &[F], x: F, beta: F) -> F {
        if f.len() == 1 {
            return f[0];
        }
        let root = beta.square_n(31);
        let next = x + root / x;
        let even = f.iter().step_by(2).copied().collect::<Vec<_>>();
        let odd = f.iter().skip(1).step_by(2).copied().collect::<Vec<_>>();
        let factor = (1..even.len()).fold(F::ONE, |v, _| v * x);
        factor * (direct(&even, next, root) + x * direct(&odd, next, root))
    }

    #[test]
    fn interleaved_projection_and_adjoint() {
        let (log_k, rate, lanes) = (5, 2, 4);
        let n = 1 << (log_k + rate);
        let msg: Vec<_> = (0..lanes << log_k)
            .map(|i| F::new(i as u64, 13 + (i * i) as u64))
            .collect();
        let encoded = encode(&msg, log_k, rate);
        let xs = windows(log_k + rate, &[0], n);
        let queries = [0, 3, n / 2, n - 2, n - 1];
        let alpha = [PX, B, PX + B];
        let induced = basis(log_k, rate, &queries, &alpha);
        for lane in 0..lanes {
            let f: Vec<_> = msg.iter().skip(lane).step_by(lanes).copied().collect();
            let parent: Vec<_> = xs.iter().map(|&x| direct(&f, x, B)).collect();
            for j in 0..n {
                let w = weights(log_k, log_k + rate, j);
                let y = (0..WIDTH).fold(F::ZERO, |s, u| s + parent[(j + u) % n] * w[u]);
                assert_eq!(encoded[j * lanes + lane], y);
            }
            let dot = f
                .iter()
                .zip(&induced)
                .fold(F::ZERO, |s, (&x, &y)| s + x * y);
            let opened = queries
                .iter()
                .zip(build_eq_table(&alpha))
                .fold(F::ZERO, |s, (&j, a)| s + a * encoded[j * lanes + lane]);
            assert_eq!(dot, opened);
        }
        for d in 0..=log_k {
            let rs = &msg[..d];
            assert_eq!(
                residual(log_k, rate, &queries, &alpha, rs),
                partial_eval_lsb(&induced, rs)
            );
        }
    }
}
