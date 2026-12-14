//! Parameters of proof-friendly CKKS with rational rescaling and their choice
//! for a square-activation network, after the Verifiable CryptoNets artifact
//! (`fhe/params.py`): same level structure, same sizing rule, same constants.
//!
//! One difference: the primes. The artifact takes `p = a·2N/4 + 1` with `a`
//! odd, so that the residue fields of `R_q` are `F_{p^4}` and its PIOP and
//! polynomial commitments can live in them. Here the proof ring `H_q` is an
//! extension chosen independently of `R_q` ([`crate::hq`]), so the primes are
//! `p ≡ 1 (mod 2N)`: `Y^N + 1` splits completely and both transforms of
//! [`crate::zq::Ntt`] exist.
//!
//! Level `l` has the primes `S_l` and modulus `q_l`: disjoint sets (rational
//! rescaling) or a nested chain `S_{l+1} ⊂ S_l` (standard rescaling, the case
//! `P_l = 1`). The output layer is neither relinearized nor rescaled, so `L`
//! is the number of squaring levels, with a key switch at every level but the
//! last. Constants, as integers modulo `q` (the product of all `U` primes):
//!
//! * `e_i`: the CRT idempotent of `p_i`; `eps_l = ∑_{i ∈ S_l} e_i`.
//! * `P_l`: the product of the primes of `S_{l+1} ∖ S_l` (1 if nested);
//!   `q_drop_l`: the product of the primes of `S_l ∖ S_{l+1}`.
//! * `z_drop_l`: the idempotent of the dropped primes.
//! * `rsc_l`: `q_drop_l^{-1}` modulo the primes of `S_{l+1}`, 0 elsewhere.

use crate::hq::{MAX_PRIMES, Scalar};
use crate::zq::{Modulus, prime_above, prime_below};

/// The largest `log₂ q` with 128-bit security for a ring degree (the HE
/// security standard, ternary secrets).
pub fn he_standard_log_q(n: usize) -> Option<f64> {
    match n {
        1024 => Some(27.0),
        2048 => Some(54.0),
        4096 => Some(109.0),
        8192 => Some(218.0),
        16384 => Some(438.0),
        32768 => Some(881.0),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rescale {
    /// A nested chain of level sets.
    Standard,
    /// Disjoint level sets.
    Rational,
}

#[derive(Clone, Debug)]
pub struct Params {
    /// The ring degree `N`.
    pub n: usize,
    /// All `U` primes, level 0's first.
    pub primes: Vec<u64>,
    /// `S_l`: the indices of the primes of level `l`.
    pub levels: Vec<Vec<usize>>,
    /// `log₂` of the input scale.
    pub delta_in: f64,
    /// `log₂` of the scale before each rescale (and of the output, last).
    pub pres: Vec<f64>,
    /// The bits each level's modulus was asked to hold.
    pub need_bits: Vec<f64>,
    /// The standard deviation of the errors.
    pub sigma: f64,
}

#[derive(Debug)]
pub struct ParameterError(pub String);

impl std::fmt::Display for ParameterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ParameterError {}

impl Params {
    pub fn num_primes(&self) -> usize {
        self.primes.len()
    }

    pub fn num_levels(&self) -> usize {
        self.levels.len()
    }

    pub fn moduli(&self) -> Vec<Modulus> {
        self.primes.iter().map(|&p| Modulus::new(p)).collect()
    }

    /// The product of the primes with the given indices.
    pub fn product(&self, indices: &[usize]) -> u128 {
        indices.iter().fold(1u128, |acc, &i| {
            acc.checked_mul(u128::from(self.primes[i])).expect("a modulus below 2^128")
        })
    }

    /// The product of all primes.
    pub fn q(&self) -> u128 {
        self.product(&(0..self.num_primes()).collect::<Vec<_>>())
    }

    pub fn log_q(&self, level: usize) -> f64 {
        self.levels[level].iter().map(|&i| (self.primes[i] as f64).log2()).sum()
    }

    pub fn log_q_top(&self) -> f64 {
        self.primes.iter().map(|&p| (p as f64).log2()).sum()
    }

    /// `e_i`.
    pub fn idem(&self, i: usize) -> Scalar {
        let mut out = [0; MAX_PRIMES];
        out[i] = 1;
        out
    }

    fn indicator(&self, indices: &[usize]) -> Scalar {
        let mut out = [0; MAX_PRIMES];
        for &i in indices {
            out[i] = 1;
        }
        out
    }

    /// `eps_l`.
    pub fn eps(&self, level: usize) -> Scalar {
        self.indicator(&self.levels[level])
    }

    /// The primes of `S_l` that the rescale of level `l` drops.
    pub fn dropped(&self, level: usize) -> Vec<usize> {
        let next = &self.levels[level + 1];
        self.levels[level].iter().copied().filter(|i| !next.contains(i)).collect()
    }

    /// The primes of `S_{l+1}` that the rescale of level `l` adds.
    pub fn added(&self, level: usize) -> Vec<usize> {
        let current = &self.levels[level];
        self.levels[level + 1].iter().copied().filter(|i| !current.contains(i)).collect()
    }

    /// `P_l` by its residues.
    pub fn p_mul(&self, level: usize) -> Scalar {
        let added = self.added(level);
        let mut out = [0; MAX_PRIMES];
        for (u, m) in self.moduli().iter().enumerate() {
            out[u] = added.iter().fold(1u64, |acc, &i| m.mul(acc, m.reduce(self.primes[i])));
        }
        out
    }

    /// `q_drop_l`.
    pub fn q_drop(&self, level: usize) -> u128 {
        self.product(&self.dropped(level))
    }

    /// `z_drop_l`.
    pub fn z_drop(&self, level: usize) -> Scalar {
        self.indicator(&self.dropped(level))
    }

    /// `rsc_l`.
    pub fn rsc(&self, level: usize) -> Scalar {
        let dropped = self.dropped(level);
        let moduli = self.moduli();
        let mut out = [0; MAX_PRIMES];
        for &u in &self.levels[level + 1] {
            let m = &moduli[u];
            let q_drop = dropped.iter().fold(1u64, |acc, &i| m.mul(acc, m.reduce(self.primes[i])));
            out[u] = m.inv(q_drop);
        }
        out
    }

    /// `⌈log₂ p_i⌉`.
    pub fn u_digit(&self, i: usize) -> u32 {
        64 - (self.primes[i] - 1).leading_zeros()
    }

    /// The range exponent of the digits of level `l`: the largest `u_i` of
    /// its primes.
    pub fn u_ks(&self, level: usize) -> u32 {
        self.levels[level].iter().map(|&i| self.u_digit(i)).max().expect("a level has primes")
    }

    /// The range exponent of the remainders of level `l`: `⌈log₂ q_drop_l⌉`.
    pub fn u_rs(&self, level: usize) -> u32 {
        128 - (self.q_drop(level) - 1).leading_zeros()
    }

    /// The bits of the canonical representatives modulo `q_l`.
    pub fn u_level(&self, level: usize) -> u32 {
        128 - (self.product(&self.levels[level]) - 1).leading_zeros()
    }

    /// `log₂` of the scale after the rescale of level `l`.
    pub fn scale_after(&self, level: usize) -> f64 {
        self.pres[level] + self.log_q(level + 1) - self.log_q(level)
    }

    pub fn report(&self) -> String {
        let mut lines = vec![format!(
            "N = {}, U = {} primes, log Delta_in = {}",
            self.n,
            self.num_primes(),
            self.delta_in
        )];
        for (l, set) in self.levels.iter().enumerate() {
            let bits: Vec<String> =
                set.iter().map(|&i| format!("{:.2}", (self.primes[i] as f64).log2())).collect();
            lines.push(format!(
                "  level {l}: primes [{}] bits, log q = {:.1} (needs {:.1}), pre {:.1}",
                bits.join(", "),
                self.log_q(l),
                self.need_bits[l],
                self.pres[l]
            ));
        }
        lines.push(format!(
            "  log q_top = {:.1} (128-bit bound {:?})",
            self.log_q_top(),
            he_standard_log_q(self.n)
        ));
        lines.join("\n")
    }
}

/// What [`choose`] sizes the moduli for.
#[derive(Clone, Debug)]
pub struct Sizing {
    /// The real scale `s_i` of each layer.
    pub layer_scales: Vec<f64>,
    /// `max |z_i|` over the wires of each layer and over the inputs the
    /// moduli must hold.
    pub maxima: Vec<f64>,
    pub delta_in: f64,
    /// `log₂` of the scales after the `L − 1` rescales.
    pub deltas: Vec<f64>,
    pub n: usize,
    pub margin: f64,
    pub min_bits: f64,
    pub max_bits: f64,
    pub rescale: Rescale,
}

impl Sizing {
    pub fn new(layer_scales: Vec<f64>, maxima: Vec<f64>, delta_in: f64, deltas: Vec<f64>) -> Self {
        Self {
            layer_scales,
            maxima,
            delta_in,
            deltas,
            n: 4096,
            margin: 2.0,
            min_bits: 40.0,
            max_bits: 50.0,
            rescale: Rescale::Standard,
        }
    }
}

/// The parameters for a network: `L = layers − 1` levels, a rescale after
/// levels `0 … L−2`, the output of level `L−1` left as an unrelinearized
/// product. Standard and rational rescaling size the moduli alike:
/// `log₂ q_l = log₂ q_{L−1} + ∑` of the ratios of the rescales below level
/// `l`, with `log₂ q_{L−1}` the least that holds every level's wires. Every
/// prime has `min_bits … max_bits` bits and is the largest admissible one
/// below its share of the bits.
pub fn choose(sizing: &Sizing) -> Result<Params, ParameterError> {
    let layers = sizing.layer_scales.len();
    assert!(layers >= 2 && sizing.maxima.len() == layers);
    let levels = layers - 1;
    if sizing.deltas.len() != levels - 1 {
        return Err(ParameterError(format!(
            "{} scale(s) after rescale are needed, {} given",
            levels - 1,
            sizing.deltas.len()
        )));
    }
    let lg = |v: f64| v.max(2f64.powi(-30)).log2();
    let (min_bits, max_bits) = (sizing.min_bits, sizing.max_bits);
    let mut sc = sizing.delta_in - sizing.layer_scales[0].log2();
    let mut need = vec![(sizing.delta_in + 1.0).max(sc + lg(sizing.maxima[0]) + 1.0)];
    let (mut drop, mut pres) = (Vec::new(), Vec::new());
    for l in 0..levels {
        let pre = 2.0 * sc - sizing.layer_scales[l + 1].log2();
        need[l] = need[l]
            .max(2.0 * sc + 2.0 * lg(sizing.maxima[l]) + 1.0)
            .max(pre + lg(sizing.maxima[l + 1]) + 1.0);
        pres.push(pre);
        if l < levels - 1 {
            drop.push(pre - sizing.deltas[l]);
            sc = sizing.deltas[l];
            need.push(sc + lg(sizing.maxima[l + 1]) + 1.0);
        }
    }
    for value in need.iter_mut() {
        *value += sizing.margin;
    }
    need[levels - 1] = need[levels - 1].max(min_bits);
    let rest: Vec<f64> = (0..levels).map(|l| drop[l..].iter().sum()).collect();
    let mut log_q_last =
        (0..levels).map(|l| need[l] - rest[l]).fold(f64::NEG_INFINITY, f64::max);
    let k_last = (log_q_last / max_bits).ceil();
    if k_last * min_bits > log_q_last {
        log_q_last = k_last * min_bits;
    }
    let log_q: Vec<f64> = (0..levels).map(|l| log_q_last + rest[l]).collect();
    let step = 2 * sizing.n as u64;
    let mut used: Vec<u64> = Vec::new();
    let mut split = |bits: f64, what: String| -> Result<Vec<u64>, ParameterError> {
        let (k_min, k) = ((bits / max_bits).ceil() as usize, (bits / min_bits).floor() as usize);
        if k < 1 || k_min > k {
            return Err(ParameterError(format!(
                "{what}: {bits:.1} bits do not split into primes of {min_bits}..{max_bits} bits"
            )));
        }
        let size = bits / k as f64;
        let mut primes = Vec::new();
        for _ in 0..k {
            let p = if size < min_bits + 0.05 {
                prime_above(min_bits, step, &used)
            } else {
                prime_below(size, step, &used)
            };
            used.push(p);
            primes.push(p);
        }
        Ok(primes)
    };
    let mut sets: Vec<Vec<u64>> = Vec::new();
    match sizing.rescale {
        Rescale::Rational => {
            for (l, &bits) in log_q.iter().enumerate() {
                sets.push(split(bits, format!("level {l}"))?);
            }
        }
        Rescale::Standard => {
            sets.push(split(log_q[levels - 1], format!("level {}", levels - 1))?);
            for l in (0..levels - 1).rev() {
                let mut set = split(drop[l], format!("rescale {l} (whole primes dropped)"))?;
                set.extend(sets[0].iter().copied());
                sets.insert(0, set);
            }
        }
    }
    let mut primes: Vec<u64> = Vec::new();
    for set in &sets {
        for &p in set {
            if !primes.contains(&p) {
                primes.push(p);
            }
        }
    }
    if primes.len() > MAX_PRIMES {
        return Err(ParameterError(format!("{} primes exceed the supported {MAX_PRIMES}", primes.len())));
    }
    let level_sets = sets
        .iter()
        .map(|set| set.iter().map(|p| primes.iter().position(|x| x == p).expect("listed")).collect())
        .collect();
    let params = Params {
        n: sizing.n,
        primes,
        levels: level_sets,
        delta_in: sizing.delta_in,
        pres,
        need_bits: need,
        sigma: 3.2,
    };
    if params.log_q_top() >= 126.0 {
        return Err(ParameterError("the modulus exceeds 126 bits".into()));
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_two_level_chain_has_consistent_constants() {
        for rescale in [Rescale::Standard, Rescale::Rational] {
            // Disjoint level sets multiply up: the rational chain is sized
            // smaller so that the product of all primes stays below 2^126.
            let mut sizing = match rescale {
                Rescale::Standard => {
                    Sizing::new(vec![0.16, 0.23, 0.22], vec![4.0, 20.0, 30.0], 27.5, vec![17.0])
                }
                Rescale::Rational => Sizing {
                    min_bits: 33.0,
                    ..Sizing::new(vec![0.16, 0.23, 0.22], vec![4.0, 20.0, 30.0], 20.0, vec![12.0])
                },
            };
            sizing.rescale = rescale;
            let target = sizing.deltas[0];
            let params = choose(&sizing).unwrap();
            assert_eq!(params.num_levels(), 2);
            let moduli = params.moduli();
            for &p in &params.primes {
                assert_eq!(p % (2 * params.n as u64), 1);
                assert!((sizing.min_bits..=sizing.max_bits + 1.0).contains(&(p as f64).log2().ceil()));
            }
            // q_drop · rsc = eps_{l+1} and rsc · z_drop = 0.
            let (rsc, z_drop, eps_next) = (params.rsc(0), params.z_drop(0), params.eps(1));
            let q_drop = params.q_drop(0);
            for (u, m) in moduli.iter().enumerate() {
                assert_eq!(m.mul(m.reduce_u128(q_drop), rsc[u]), eps_next[u]);
                assert_eq!(m.mul(rsc[u], z_drop[u]), 0);
            }
            match rescale {
                Rescale::Standard => {
                    assert!(params.added(0).is_empty());
                    assert!(params.levels[1].iter().all(|i| params.levels[0].contains(i)));
                    assert_eq!(params.p_mul(0)[..params.num_primes()], vec![1; params.num_primes()][..]);
                }
                Rescale::Rational => {
                    assert!(params.levels[1].iter().all(|i| !params.levels[0].contains(i)));
                    assert_eq!(params.added(0), params.levels[1]);
                }
            }
            // The scale after the rescale is the requested one up to the
            // primes' distance from powers of two.
            assert!((params.scale_after(0) - target).abs() < 0.2, "{}", params.report());
        }
    }
}
