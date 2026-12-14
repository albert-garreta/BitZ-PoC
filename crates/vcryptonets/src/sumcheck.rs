//! The two sumchecks of the protocol, over `H_q`. Tables are indexed with
//! variable `t` at bit `t` of the index; round `t` binds variable `t`, so the
//! challenges form the point in the order [`Hq::eq_table`] and [`Hq::mle`]
//! use. A round polynomial of degree `d` is sent by its values at `0, 2, …,
//! d`; the value at 1 is the claim minus the value at 0.
//!
//! Soundness is per prime: over the field `F_{p_u^4}` a false claim survives
//! a round with probability at most `d / p_u^4`.

use bitz::transcript::traits::Transcript;
use rayon::prelude::*;

use crate::hq::{H, Hq};

/// Tables below this size are folded on one thread.
const PARALLEL_FROM: usize = 1 << 10;

fn fold(hq: &Hq, table: &mut Vec<H>, r: &H) {
    let half = table.len() / 2;
    let bind = |pair: &[H]| hq.add(&pair[0], &hq.mul(r, &hq.sub(&pair[1], &pair[0])));
    let next: Vec<H> = if half >= PARALLEL_FROM {
        table.par_chunks(2).map(bind).collect()
    } else {
        table.chunks(2).map(bind).collect()
    };
    *table = next;
}

fn sum_rows<const K: usize>(hq: &Hq, len: usize, row: impl Fn(usize) -> [H; K] + Sync) -> [H; K] {
    let add = |mut a: [H; K], b: [H; K]| {
        for (x, y) in a.iter_mut().zip(&b) {
            *x = hq.add(x, y);
        }
        a
    };
    if len >= PARALLEL_FROM {
        (0..len).into_par_iter().map(&row).reduce(|| [H::ZERO; K], add)
    } else {
        (0..len).map(&row).fold([H::ZERO; K], add)
    }
}

/// `∑_j a(j)·(k₀·x0(j)² + k₁·x0(j)·x1(j) + k₂·x1(j)²)`: the prover. Returns
/// the round messages (values at 0, 2, 3), the point, and the values of `a`,
/// `x0`, `x1` at it.
pub fn prove_form<T: Transcript>(
    hq: &Hq,
    transcript: &mut T,
    mut a: Vec<H>,
    mut x0: Vec<H>,
    mut x1: Vec<H>,
    k: &[H; 3],
) -> (Vec<[H; 3]>, Vec<H>, [H; 3]) {
    assert!(a.len().is_power_of_two() && a.len() == x0.len() && a.len() == x1.len());
    let form = |a: &H, x0: &H, x1: &H| {
        // a·(x0·(k₀·x0 + k₁·x1) + k₂·x1²)
        let inner = hq.add(&hq.mul(&k[0], x0), &hq.mul(&k[1], x1));
        let value = hq.add(&hq.mul(x0, &inner), &hq.mul(&k[2], &hq.square(x1)));
        hq.mul(a, &value)
    };
    let (mut rounds, mut point) = (Vec::new(), Vec::new());
    while a.len() > 1 {
        let half = a.len() / 2;
        let message = sum_rows(hq, half, |i| {
            let (a0, a1) = (a[2 * i], a[2 * i + 1]);
            let (p0, p1) = (x0[2 * i], x0[2 * i + 1]);
            let (q0, q1) = (x1[2 * i], x1[2 * i + 1]);
            let (da, dp, dq) = (hq.sub(&a1, &a0), hq.sub(&p1, &p0), hq.sub(&q1, &q0));
            // The values at 2 and 3 by stepping along the line.
            let (a2, p2, q2) = (hq.add(&a1, &da), hq.add(&p1, &dp), hq.add(&q1, &dq));
            let (a3, p3, q3) = (hq.add(&a2, &da), hq.add(&p2, &dp), hq.add(&q2, &dq));
            [form(&a0, &p0, &q0), form(&a2, &p2, &q2), form(&a3, &p3, &q3)]
        });
        hq.absorb(transcript, &message);
        let r = hq.sample(transcript);
        fold(hq, &mut a, &r);
        fold(hq, &mut x0, &r);
        fold(hq, &mut x1, &r);
        rounds.push(message);
        point.push(r);
    }
    (rounds, point, [a[0], x0[0], x1[0]])
}

/// `∑_x ∑_t f_t(x)·z_t(x)`: the prover. Returns the round messages (values
/// at 0, 2), the point, and the values of every `f_t` and `z_t` at it.
pub fn prove_products<T: Transcript>(
    hq: &Hq,
    transcript: &mut T,
    mut pairs: Vec<(Vec<H>, Vec<H>)>,
) -> (Vec<[H; 2]>, Vec<H>, Vec<(H, H)>) {
    let len = pairs[0].0.len();
    assert!(len.is_power_of_two());
    assert!(pairs.iter().all(|(f, z)| f.len() == len && z.len() == len));
    let (mut rounds, mut point) = (Vec::new(), Vec::new());
    let mut current = len;
    while current > 1 {
        let half = current / 2;
        let message = sum_rows(hq, half, |i| {
            let (mut at0, mut at2) = (H::ZERO, H::ZERO);
            for (f, z) in &pairs {
                let (f0, f1, z0, z1) = (f[2 * i], f[2 * i + 1], z[2 * i], z[2 * i + 1]);
                let f2 = hq.add(&f1, &hq.sub(&f1, &f0));
                let z2 = hq.add(&z1, &hq.sub(&z1, &z0));
                at0 = hq.add(&at0, &hq.mul(&f0, &z0));
                at2 = hq.add(&at2, &hq.mul(&f2, &z2));
            }
            [at0, at2]
        });
        hq.absorb(transcript, &message);
        let r = hq.sample(transcript);
        for (f, z) in pairs.iter_mut() {
            fold(hq, f, &r);
            fold(hq, z, &r);
        }
        rounds.push(message);
        point.push(r);
        current = half;
    }
    let finals = pairs.iter().map(|(f, z)| (f[0], z[0])).collect();
    (rounds, point, finals)
}

/// The verifier's side of the rounds: from the claimed sum to the claim on
/// the round polynomials' last value, and the point. `None` on a malformed
/// message.
pub fn verify_rounds<T: Transcript, const K: usize>(
    hq: &Hq,
    transcript: &mut T,
    mut claim: H,
    rounds: &[[H; K]],
    variables: usize,
) -> Option<(H, Vec<H>)> {
    if rounds.len() != variables {
        return None;
    }
    let mut point = Vec::with_capacity(variables);
    for message in rounds {
        hq.absorb(transcript, message);
        let r = hq.sample(transcript);
        // Values at 0, 1, 2, …: the value at 1 is the claim minus that at 0.
        let mut values = Vec::with_capacity(K + 1);
        values.push(message[0]);
        values.push(hq.sub(&claim, &message[0]));
        values.extend_from_slice(&message[1..]);
        claim = hq.interpolate(&values, &r);
        point.push(r);
    }
    Some((claim, point))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ckks::Prng;
    use crate::hq::D;
    use bitz::transcript::Blake3Transcript;

    fn random_table(hq: &Hq, rng: &mut Prng, len: usize) -> Vec<H> {
        (0..len)
            .map(|_| {
                let mut out = H::ZERO;
                for (u, m) in hq.moduli.iter().enumerate() {
                    for i in 0..D {
                        out.0[u][i] = rng.below(m.p);
                    }
                }
                out
            })
            .collect()
    }

    #[test]
    fn both_sumchecks_are_complete_and_bind_the_tables() {
        let primes = [crate::zq::prime_below(45.0, 512, &[]), crate::zq::prime_below(44.0, 512, &[])];
        let hq = Hq::new(&primes);
        let mut rng = Prng::new(9, "sumcheck");
        for variables in [0usize, 1, 5, 11] {
            let len = 1 << variables;
            let (a, x0, x1) =
                (random_table(&hq, &mut rng, len), random_table(&hq, &mut rng, len), random_table(&hq, &mut rng, len));
            let k: [H; 3] = random_table(&hq, &mut rng, 3).try_into().unwrap();
            let form = |a: &H, p: &H, q: &H| {
                let value = hq.add(
                    &hq.add(&hq.mul(&k[0], &hq.square(p)), &hq.mul(&k[1], &hq.mul(p, q))),
                    &hq.mul(&k[2], &hq.square(q)),
                );
                hq.mul(a, &value)
            };
            let sum = (0..len).fold(H::ZERO, |acc, j| hq.add(&acc, &form(&a[j], &x0[j], &x1[j])));
            let mut prover = Blake3Transcript::new();
            let (rounds, point, finals) =
                prove_form(&hq, &mut prover, a.clone(), x0.clone(), x1.clone(), &k);
            let mut verifier = Blake3Transcript::new();
            let (last, verifier_point) =
                verify_rounds(&hq, &mut verifier, sum, &rounds, variables).unwrap();
            assert_eq!(point, verifier_point);
            assert_eq!(last, form(&finals[0], &finals[1], &finals[2]));
            assert_eq!(finals[0], hq.mle(&a, &point));
            assert_eq!(finals[2], hq.mle(&x1, &point));
            if variables > 0 {
                let mut verifier = Blake3Transcript::new();
                let (last, _) =
                    verify_rounds(&hq, &mut verifier, hq.add(&sum, &hq.one()), &rounds, variables).unwrap();
                assert_ne!(last, form(&finals[0], &finals[1], &finals[2]));
            }

            let pairs: Vec<(Vec<H>, Vec<H>)> = (0..3)
                .map(|_| (random_table(&hq, &mut rng, len), random_table(&hq, &mut rng, len)))
                .collect();
            let sum = pairs.iter().fold(H::ZERO, |acc, (f, z)| {
                (0..len).fold(acc, |acc, j| hq.add(&acc, &hq.mul(&f[j], &z[j])))
            });
            let mut prover = Blake3Transcript::new();
            let (rounds, point, finals) = prove_products(&hq, &mut prover, pairs.clone());
            let mut verifier = Blake3Transcript::new();
            let (last, verifier_point) =
                verify_rounds(&hq, &mut verifier, sum, &rounds, variables).unwrap();
            assert_eq!(point, verifier_point);
            let expected = finals.iter().fold(H::ZERO, |acc, (f, z)| hq.add(&acc, &hq.mul(f, z)));
            assert_eq!(last, expected);
            assert_eq!(finals[1].1, hq.mle(&pairs[1].1, &point));
        }
    }
}
