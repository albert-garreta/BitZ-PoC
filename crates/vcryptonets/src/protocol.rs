//! The argument: the outputs are the circuit's evaluation on the inputs.
//!
//! Notation. `R = Z_q[Y]/(Y^N + 1)`; wires of level `l` are zero at the
//! primes outside `S_l`. For a level `l`, `lc_l[j] = (x0, x1)` is the input
//! of the squares, `M` the matrix of layer `l + 1`, and with products taken
//! in `Z_q[Y]` (not reduced modulo `Y^N + 1`)
//!
//! ```text
//!     l3_l[g][c] = ∑_j M[g, j]·pm_l[j][c],   pm_l[j] = (x0², 2·x0·x1, x1²).
//! ```
//!
//! The statement is the system of congruences modulo `(Y^N + 1, q)`
//!
//! ```text
//!  KS(l, g):     l3_l[g][2] − ∑_{i ∈ S_l} e_i·w_{l,i}[g]                        ≡ 0
//!  RS(l, g, b):  (rsc_l + zdrop_l)·(P_l·(l3_l[g][b] + ∑_i evk_{l,b,i}·w_{l,i}[g]
//!                   + [b = 0]·eps_l·b_{l+1}[g]) − r_l[g][b]) − eps_{l+1}·V_l[g][b] ≡ 0
//!  OUT(g, c):    l3_{L−1}[g][c] + [c = 0]·eps·b_L[g] − c_out[g][c]             ≡ 0
//! ```
//!
//! for `l < L − 1`, with `lc_0 = M_0·c_in + eps_0·b_0` and `lc_{l+1} =
//! eps_{l+1}·V_l`: in the committed integers `w` (digits), `r` (remainders)
//! and `V`, whose ranges the commitment to their bits enforces
//! ([`crate::layout`]), in the public `c_in`, `c_out`, `evk`, and in the
//! model.
//!
//! Protocol, over the extension ring `H_q` ([`crate::hq`]):
//!
//! 1. The prover commits to the bits (BitZ). The verifier sends `ρ` and `τ`:
//!    congruence `(l, g, c)` gets the coefficient `τ^(3l+c)·eq(ρ_l, g)`.
//! 2. The prover sends the quotient `Q ∈ H_q[Y]`, `deg Q ≤ N − 2`, of the
//!    combination `T = (Y^N + 1)·Q`. Since `T mod (Y^N − 1) = 2Q`, it is
//!    computed on the `N`-th roots of unity with cyclic transforms of size
//!    `N`. It travels in the clear, or as a second BitZ commitment to its
//!    limbs that is opened at `α` with the witness's row functional
//!    ([`Options::committed_quotient`]).
//! 3. The verifier sends `α`; from here every polynomial `x(Y)` is replaced
//!    by its value `x(α) ∈ H_q` (its "hash"). The prover sends the
//!    `eq(ρ_l, ·)`-folds of the hashes of `w`, `r`, `V` and of the biases,
//!    and `S_l = ∑_j a_l(j)·Φ_l(lc_l[j](α))`, where `a_l(j) = ∑_g eq(ρ_l,
//!    g)·M[g, j]` and `Φ_l` is the quadratic form that the coefficients put
//!    on `(x0², 2·x0·x1, x1²)`. The verifier hashes `c_out` and `evk` and
//!    checks `T(α) = (α^N + 1)·Q(α)`.
//! 4. One sumcheck of degree 3 per level reduces `S_l` to `a_l` (a claim on
//!    the model) and `lc_l(α)` at a point `r_l`. For `l ≥ 1` the latter is a
//!    claim on the hash of `V_{l−1}`; for `l = 0` one more sumcheck of
//!    degree 2 over the inputs reduces it to the model and to the hashes of
//!    `c_in`, which the verifier computes.
//! 5. All claims on the committed bits have the row functional `α^k·2^j`:
//!    a random combination is one tensor claim, opened by BitZ
//!    ([`crate::lift`]). The claims on the model are checked directly, or
//!    opened against the model owner's commitment ([`crate::weights`]).
//!
//! Soundness, prime by prime over `F = F_{p_u^4}` (a sketch, not a proof):
//! a violated congruence survives the combination with probability at most
//! `(m + 3L)/|F|`, a wrong quotient the evaluation at `α` with `(2N − 2)/|F|`,
//! the sumchecks with `3·(variables)/|F|`, the combinations of claims with
//! `(claims)/|F|`; the rest is BitZ's error and that of the lift.

use std::time::Instant;

use bitz::IntegerMatrixLayout;
use bitz::ligerito_flock::FlockCommitHint;
use bitz::piop::spartan::protocol::bitz_opener::{BitZLigerito, BitZOpener, Commitment};
use bitz::transcript::Blake3Transcript;
use bitz::transcript::traits::Transcript;
use rayon::prelude::*;

use crate::circuit::{Model, Trace, Wires};
use crate::ckks::{Crt, PublicKeys, Ring};
use crate::hq::{D, H, Hq, MAX_PRIMES, Scalar};
use crate::layout::{Element, LIMB_BITS, QuotientLayout, WitnessClaim, WitnessLayout, column_weights};
use crate::lift::{TensorOpening, fold_columns, fold_to_h, lift_all, prove_tensor, verify_tensor};
use crate::params::Params;
use crate::sumcheck::{prove_form, prove_products, verify_rounds};
use crate::weights::{self, ClaimKind, WeightClaim, WeightLayout, WeightsProof};
use crate::zq::Modulus;

/// The choices of a setup.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The model is the model owner's commitment (the verifier then holds
    /// the architecture only); otherwise it is public.
    pub committed_model: bool,
    /// The quotient is committed with BitZ and opened at `α`; otherwise it
    /// is sent in the clear.
    pub committed_quotient: bool,
    /// The Ligerito ladder of the BitZ openers.
    pub ligerito: BitZLigerito,
    pub target_bits: usize,
}

/// What the prover and the verifier share.
pub struct Setup {
    pub params: Params,
    pub hq: Hq,
    pub crt: Crt,
    pub ring: Ring,
    /// The architecture and index spaces; with a public model, the model.
    pub shape: Model,
    pub layout: WitnessLayout,
    pub opener: BitZOpener,
    /// The layout and the opener of the model owner's commitment (`None`:
    /// the model is public).
    pub weights: Option<(WeightLayout, BitZOpener)>,
    /// The layout and the opener of a committed quotient (`None`: it is
    /// sent in the clear).
    pub quotient: Option<(QuotientLayout, BitZOpener)>,
    pub target_bits: usize,
}

impl Setup {
    /// `committed`: the model is the model owner's commitment (the verifier
    /// then holds the architecture only). The quotient is sent in the clear
    /// and the openings run BitZ's `fast` ladder.
    pub fn new(params: &Params, model: &Model, committed: bool, target_bits: usize) -> Result<Self, String> {
        let options = Options {
            committed_model: committed,
            committed_quotient: false,
            ligerito: BitZLigerito::Fast,
            target_bits,
        };
        Self::with_options(params, model, &options)
    }

    pub fn with_options(params: &Params, model: &Model, options: &Options) -> Result<Self, String> {
        let (ligerito, target_bits) = (options.ligerito, options.target_bits);
        let layout = WitnessLayout::new(params, model);
        let opener = BitZOpener::new(
            IntegerMatrixLayout { row_vars: layout.log_rows, col_vars: layout.log_columns },
            ligerito,
            target_bits,
        )
        .map_err(|error| format!("the witness opener: {error:?}"))?;
        let weights = if options.committed_model {
            let layout = WeightLayout::new(model);
            let opener = layout.opener(ligerito, target_bits)?;
            Some((layout, opener))
        } else {
            None
        };
        let quotient = if options.committed_quotient {
            let layout = QuotientLayout::new(params);
            let opener = BitZOpener::new(
                IntegerMatrixLayout { row_vars: layout.log_rows, col_vars: layout.log_columns },
                ligerito,
                target_bits,
            )
            .map_err(|error| format!("the quotient opener: {error:?}"))?;
            Some((layout, opener))
        } else {
            None
        };
        Ok(Self {
            params: params.clone(),
            hq: Hq::new(&params.primes),
            crt: Crt::new(&params.primes),
            ring: Ring::new(params.n, &params.primes),
            shape: if options.committed_model { model.shape_only() } else { model.clone() },
            layout,
            opener,
            weights,
            quotient,
            target_bits,
        })
    }

    /// The model owner's commitment.
    pub fn commit_model(&self, model: &Model) -> Result<FlockCommitHint, String> {
        let (layout, opener) = self.weights.as_ref().ok_or("the model is public")?;
        opener.commit(layout.build(model)).map_err(|error| format!("the model commitment: {error:?}"))
    }

    fn levels(&self) -> usize {
        self.params.num_levels()
    }

    /// The bits of `ρ_l`: the outputs of layer `l + 1`.
    fn rho_bits(&self, level: usize) -> usize {
        self.shape.layers[level + 1].out_bits
    }

    fn statement_digest(&self, keys: &PublicKeys, inputs: &Wires, outputs: &Wires) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key("vcryptonets/statement/v1");
        let params = &self.params;
        hasher.update(&(params.n as u64).to_le_bytes());
        for &prime in &params.primes {
            hasher.update(&prime.to_le_bytes());
        }
        for set in &params.levels {
            hasher.update(&(set.len() as u64).to_le_bytes());
            for &index in set {
                hasher.update(&(index as u64).to_le_bytes());
            }
        }
        hasher.update(&params.delta_in.to_le_bytes());
        for pre in &params.pres {
            hasher.update(&pre.to_le_bytes());
        }
        hasher.update(&self.shape.shape_digest());
        match &self.weights {
            None => hasher.update(&self.shape.digest()),
            Some((layout, _)) => hasher.update(format!("{layout:?}").as_bytes()),
        };
        for value in [self.layout.log_rows, self.layout.log_columns, self.layout.used, self.target_bits] {
            hasher.update(&(value as u64).to_le_bytes());
        }
        let quotient = self.quotient.as_ref().map_or(0, |(layout, _)| 1 + layout.log_columns);
        hasher.update(&(quotient as u64).to_le_bytes());
        hasher.update(&keys.digest());
        hasher.update(&inputs.digest("vcryptonets/inputs/v1"));
        hasher.update(&outputs.digest("vcryptonets/outputs/v1"));
        *hasher.finalize().as_bytes()
    }

    /// `(rsc_l + zdrop_l)` and `(rsc_l + zdrop_l)·P_l`.
    fn rescale_scalars(&self, level: usize) -> (Scalar, Scalar) {
        let s = self.hq.scalar_add(&self.params.rsc(level), &self.params.z_drop(level));
        (s, self.hq.scalar_mul(&s, &self.params.p_mul(level)))
    }

    /// The coefficients the combination puts on `(x0², x0·x1, x1²)` at a
    /// level, and those on the components of `l3` (the first without the
    /// factor 2 of the cross term).
    fn forms(&self, tau: &[H], level: usize) -> ([H; 3], [H; 3]) {
        let hq = &self.hq;
        let t = &tau[3 * level..3 * level + 3];
        let on_l3 = if level + 1 < self.levels() {
            let (_, sp) = self.rescale_scalars(level);
            [hq.mul_scalar(&t[0], &sp), hq.mul_scalar(&t[1], &sp), t[2]]
        } else {
            [t[0], t[1], t[2]]
        };
        ([on_l3[0], hq.double(&on_l3[1]), on_l3[2]], on_l3)
    }
}

/// The proof.
#[derive(Clone, Debug)]
pub struct Proof {
    /// The commitment to the witness bits.
    pub commitment: Commitment,
    pub quotient: Quotient,
    /// Per key-switching level: the folds at `ρ_l` of the hashes of the
    /// digits, of the remainders and of the values (committed form).
    pub digits: Vec<Vec<H>>,
    pub rems: Vec<[H; 2]>,
    pub vals: Vec<[H; 2]>,
    /// Per level: the bias of layer `l + 1` at `ρ_l`.
    pub bias_rho: Vec<H>,
    /// Per level: `S_l`.
    pub sums: Vec<H>,
    pub levels: Vec<LevelProof>,
    /// The bias of layer 0 at `r_0`.
    pub bias0: H,
    pub input_rounds: Vec<[H; 2]>,
    /// The model claim of layer 0 at `(r_0, r')`.
    pub model0: H,
    pub witness: TensorOpening,
    pub weights: Option<WeightsProof>,
}

/// The quotient `Q`.
#[derive(Clone, Debug)]
pub enum Quotient {
    /// Its `N − 1` coefficients.
    Clear(Vec<H>),
    /// A BitZ commitment to its limbs, `Q(α)` and the opening.
    Committed { commitment: Commitment, value: H, opening: TensorOpening },
}

#[derive(Clone, Debug)]
pub struct LevelProof {
    pub rounds: Vec<[H; 3]>,
    /// `a_l(r_l)`: the model claim of layer `l + 1` at `(ρ_l, r_l)`.
    pub model: H,
    /// Level 0: `lc_0(α)` at `r_0`. Level `l ≥ 1`: the hash of `V_{l−1}` at
    /// `r_l`.
    pub x: [H; 2],
}

/// The bytes of the proof by part.
#[derive(Clone, Debug, Default)]
pub struct ProofSize {
    pub quotient: usize,
    pub piop: usize,
    pub witness_opening: usize,
    pub weights_opening: usize,
}

impl ProofSize {
    pub fn total(&self) -> usize {
        self.quotient + self.piop + self.witness_opening + self.weights_opening
    }
}

impl Proof {
    pub fn size(&self, hq: &Hq) -> ProofSize {
        let element = hq.element_bytes();
        let mut count = self.bias_rho.len() + self.sums.len() + 2;
        count += self.digits.iter().map(Vec::len).sum::<usize>() + 2 * self.rems.len() + 2 * self.vals.len();
        count += self.levels.iter().map(|level| 3 * level.rounds.len() + 3).sum::<usize>();
        count += 2 * self.input_rounds.len();
        let quotient = match &self.quotient {
            Quotient::Clear(coefficients) => coefficients.len() * element,
            Quotient::Committed { opening, .. } => 32 + element + opening.size_bytes(),
        };
        ProofSize {
            quotient,
            piop: 32 + count * element,
            witness_opening: self.witness.size_bytes(),
            weights_opening: self.weights.as_ref().map_or(0, |proof| proof.size_bytes(hq)),
        }
    }
}

/// Seconds per phase of the prover.
#[derive(Clone, Debug, Default)]
pub struct Timings {
    pub commit: f64,
    pub quotient: f64,
    pub hashing: f64,
    pub sumchecks: f64,
    pub witness_opening: f64,
    pub quotient_opening: f64,
    pub weights_opening: f64,
    pub total: f64,
}

/// `α^k` for `k < N`, also prime by prime.
struct Powers {
    all: Vec<H>,
    per_prime: Vec<Vec<[u64; D]>>,
}

impl Powers {
    fn new(hq: &Hq, alpha: &H, n: usize) -> Self {
        let mut all = Vec::with_capacity(n);
        let mut current = hq.one();
        for _ in 0..n {
            all.push(current);
            current = hq.mul(&current, alpha);
        }
        let per_prime = (0..hq.primes()).map(|u| all.iter().map(|value| value.0[u]).collect()).collect();
        Self { all, per_prime }
    }
}

/// `∑_k coeffs[k]·α^k` at one prime.
fn hash_poly(modulus: &Modulus, powers: &[[u64; D]], coeffs: &[u64]) -> [u64; D] {
    let bits = modulus.bits();
    let chunk = if 2 * bits < 127 { 1usize << (127 - 2 * bits).min(16) } else { 1 };
    let mut out = [0u64; D];
    for (block, table) in coeffs.chunks(chunk).zip(powers.chunks(chunk)) {
        let mut acc = [0u128; D];
        for (&c, power) in block.iter().zip(table) {
            for i in 0..D {
                acc[i] += u128::from(c) * u128::from(power[i]);
            }
        }
        for i in 0..D {
            out[i] = modulus.add(out[i], modulus.reduce_u128(acc[i]));
        }
    }
    out
}

/// The hash of every polynomial of `wires`: `[gate·comps + comp]`.
fn hash_wires(hq: &Hq, powers: &Powers, wires: &Wires) -> Vec<H> {
    let mut out = vec![H::ZERO; wires.gates * wires.comps];
    out.par_chunks_mut(wires.comps.max(1)).enumerate().for_each(|(g, dst)| {
        for (comp, slot) in dst.iter_mut().enumerate() {
            for (k, &u) in wires.set.iter().enumerate() {
                slot.0[u] = hash_poly(&hq.moduli[u], &powers.per_prime[u], wires.poly(g, comp, k));
            }
        }
    });
    out
}

/// The hashes of the evaluation key of a level: `[b][i]`.
fn hash_key(setup: &Setup, powers: &Powers, keys: &PublicKeys, level: usize) -> [Vec<H>; 2] {
    let n = setup.params.n;
    let set = &setup.params.levels[level];
    let hash = |b: usize| -> Vec<H> {
        (0..set.len())
            .map(|i| {
                let mut value = H::ZERO;
                for &u in set {
                    let poly = &keys.evk[level].key[b][i][u * n..(u + 1) * n];
                    value.0[u] = hash_poly(&setup.hq.moduli[u], &powers.per_prime[u], poly);
                }
                value
            })
            .collect()
    };
    [hash(0), hash(1)]
}

fn sum(hq: &Hq, values: &[H]) -> H {
    values.iter().fold(H::ZERO, |acc, value| hq.add(&acc, value))
}

fn form(hq: &Hq, k: &[H; 3], x0: &H, x1: &H) -> H {
    let inner = hq.add(&hq.mul(&k[0], x0), &hq.mul(&k[1], x1));
    hq.add(&hq.mul(x0, &inner), &hq.mul(&k[2], &hq.square(x1)))
}

/// `∑_g eq[g]·poly_g(Y)` for integer polynomials given coefficient by
/// coefficient as residues.
fn fold_polys(
    hq: &Hq,
    eq: &[H],
    gates: usize,
    n: usize,
    coefficient: impl Fn(usize, usize) -> Scalar + Sync,
) -> Vec<H> {
    let chunk = gates.div_ceil(rayon::current_num_threads().max(1)).max(1);
    (0..gates)
        .into_par_iter()
        .chunks(chunk)
        .map(|block| {
            let mut acc = vec![H::ZERO; n];
            for g in block {
                for (k, slot) in acc.iter_mut().enumerate() {
                    *slot = hq.add(slot, &hq.mul_scalar(&eq[g], &coefficient(g, k)));
                }
            }
            acc
        })
        .reduce(
            || vec![H::ZERO; n],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(&b) {
                    *x = hq.add(x, y);
                }
                a
            },
        )
}

fn scalar_i64(hq: &Hq, value: i64) -> Scalar {
    let mut out = [0; MAX_PRIMES];
    for (u, modulus) in hq.moduli.iter().enumerate() {
        out[u] = modulus.reduce_i64(value);
    }
    out
}

/// The constants of a key-switching level.
struct LevelConstants {
    /// `rsc_l + zdrop_l`.
    s: Scalar,
    p: Scalar,
    eps: Scalar,
    eps_next: Scalar,
    /// `e_i` for `i ∈ S_l`.
    idem: Vec<Scalar>,
}

impl LevelConstants {
    fn new(setup: &Setup, level: usize) -> Self {
        let params = &setup.params;
        Self {
            s: setup.rescale_scalars(level).0,
            p: params.p_mul(level),
            eps: params.eps(level),
            eps_next: params.eps(level + 1),
            idem: params.levels[level].iter().map(|&prime| params.idem(prime)).collect(),
        }
    }
}

/// The linear part of the combination at a key-switching level, as a
/// function of the (signed) folds `W_i`, `R_b`, `V_b`, the bias fold and
/// what multiplies `W_i` inside the rescale (`key[b][i]`: the hashes of the
/// evaluation key for the verifier, nothing for the prover's coefficient
/// domain, where those products are added in the transform domain). `t`:
/// the three powers of `τ` of the level.
#[allow(clippy::too_many_arguments)]
fn linear_level(
    hq: &Hq,
    constants: &LevelConstants,
    t: &[H],
    digits: &[H],
    rems: &[H; 2],
    vals: &[H; 2],
    bias: &H,
    key: Option<&[Vec<H>; 2]>,
) -> H {
    let mut ks = H::ZERO;
    for (digit, idem) in digits.iter().zip(&constants.idem) {
        ks = hq.add(&ks, &hq.mul_scalar(digit, idem));
    }
    let mut total = hq.neg(&hq.mul(&t[2], &ks));
    for b in 0..2 {
        let mut inner = if b == 0 { hq.mul_scalar(bias, &constants.eps) } else { H::ZERO };
        if let Some(key) = key {
            for (digit, hash) in digits.iter().zip(&key[b]) {
                inner = hq.add(&inner, &hq.mul(hash, digit));
            }
        }
        let scaled = hq.sub(&hq.mul_scalar(&inner, &constants.p), &rems[b]);
        let term = hq.sub(&hq.mul_scalar(&scaled, &constants.s), &hq.mul_scalar(&vals[b], &constants.eps_next));
        total = hq.add(&total, &hq.mul(&t[b], &term));
    }
    total
}

/// The transform-domain accumulator of the squares of one level.
struct Accumulator {
    data: Vec<Vec<[u128; D]>>,
    count: u128,
    x0: Vec<u64>,
    x1: Vec<u64>,
}

impl Accumulator {
    fn new(width: usize, n: usize) -> Self {
        Self { data: vec![vec![[0; D]; n]; width], count: 0, x0: vec![0; n], x1: vec![0; n] }
    }

    fn reduce(&mut self, moduli: &[&Modulus]) {
        for (table, modulus) in self.data.iter_mut().zip(moduli) {
            for entry in table.iter_mut() {
                for value in entry.iter_mut() {
                    *value = u128::from(modulus.reduce_u128(*value));
                }
            }
        }
        self.count = 1;
    }
}

/// `T mod (Y^N − 1)` halved: the quotient, as `N` coefficients (the last is
/// zero for a satisfied system).
#[allow(clippy::too_many_arguments)]
fn quotient(
    setup: &Setup,
    keys: &PublicKeys,
    trace: &Trace,
    tau: &[H],
    eq: &[Vec<H>],
    folded_rows: &[Vec<H>],
    bias_rho: &[H],
    model: &Model,
) -> Vec<H> {
    let (hq, params, ring) = (&setup.hq, &setup.params, &setup.ring);
    let n = params.n;
    let levels = setup.levels();
    // The transform-domain part, prime by prime, and the coefficient part.
    let mut transform: Vec<Vec<[u64; D]>> = vec![vec![[0; D]; n]; hq.primes()];
    let mut linear = vec![H::ZERO; n];

    for level in 0..levels {
        let set = &params.levels[level];
        let (k, on_l3) = setup.forms(tau, level);
        let lc = &trace.lc[level];
        let positions = &model.layers[level].out_pos;
        let moduli: Vec<&Modulus> = set.iter().map(|&u| &hq.moduli[u]).collect();
        let largest = moduli.iter().map(|m| u128::from(m.p)).max().expect("a prime");
        let cap = u128::MAX / (3 * largest * largest) - 1;
        // Few, long segments: every segment owns an accumulator.
        let segment = (lc.gates / (4 * rayon::current_num_threads().max(1))).max(1);
        let merged = (0..lc.gates)
            .into_par_iter()
            .with_min_len(segment)
            .fold(
                || Accumulator::new(set.len(), n),
                |mut acc, j| {
                    let a = &folded_rows[level][positions[j] as usize];
                    if *a == H::ZERO {
                        return acc;
                    }
                    if acc.count >= cap {
                        acc.reduce(&moduli);
                    }
                    acc.count += 1;
                    let coefficients = [hq.mul(a, &k[0]), hq.mul(a, &k[1]), hq.mul(a, &k[2])];
                    let Accumulator { data, x0, x1, .. } = &mut acc;
                    for (pos, &u) in set.iter().enumerate() {
                        let ntt = &ring.ntts[u];
                        let modulus = &ntt.modulus;
                        x0.copy_from_slice(lc.poly(j, 0, pos));
                        x1.copy_from_slice(lc.poly(j, 1, pos));
                        ntt.forward_cyclic(x0);
                        ntt.forward_cyclic(x1);
                        let (c0, c1, c2) = (coefficients[0].0[u], coefficients[1].0[u], coefficients[2].0[u]);
                        for ((entry, &p), &q) in data[pos].iter_mut().zip(x0.iter()).zip(x1.iter()) {
                            let (m0, m1, m2) = (
                                u128::from(modulus.mul(p, p)),
                                u128::from(modulus.mul(p, q)),
                                u128::from(modulus.mul(q, q)),
                            );
                            for i in 0..D {
                                entry[i] += u128::from(c0[i]) * m0 + u128::from(c1[i]) * m1 + u128::from(c2[i]) * m2;
                            }
                        }
                    }
                    acc
                },
            )
            .reduce(
                || Accumulator::new(set.len(), n),
                |mut a, mut b| {
                    a.reduce(&moduli);
                    b.reduce(&moduli);
                    for (ta, tb) in a.data.iter_mut().zip(&b.data) {
                        for (x, y) in ta.iter_mut().zip(tb) {
                            for i in 0..D {
                                x[i] += y[i];
                            }
                        }
                    }
                    a.count = 2;
                    a
                },
            );
        for (pos, &u) in set.iter().enumerate() {
            let modulus = &hq.moduli[u];
            for (dst, src) in transform[u].iter_mut().zip(&merged.data[pos]) {
                for i in 0..D {
                    dst[i] = modulus.add(dst[i], modulus.reduce_u128(src[i]));
                }
            }
        }

        let gates = model.layers[level + 1].n_out;
        if level + 1 == levels {
            // OUT: τ^(3l+c)·([c = 0]·eps·b − c_out[c]).
            let out = &trace.outputs;
            let eps = params.eps(level);
            for c in 0..3 {
                let folded = fold_polys(hq, &eq[level], gates, n, |g, kk| {
                    let mut scalar = [0; MAX_PRIMES];
                    for (pos, &u) in out.set.iter().enumerate() {
                        scalar[u] = out.poly(g, c, pos)[kk];
                    }
                    scalar
                });
                for (kk, slot) in linear.iter_mut().enumerate() {
                    let mut term = hq.neg(&folded[kk]);
                    if c == 0 && kk == 0 {
                        term = hq.add(&term, &hq.mul_scalar(&bias_rho[level], &eps));
                    }
                    *slot = hq.add(slot, &hq.mul(&tau[3 * level + c], &term));
                }
            }
            continue;
        }

        // The folds of the signed digits, of the remainders and of the values.
        let width = set.len();
        let (digits, rems, vals) = (&trace.digits[level], &trace.rems[level], &trace.vals[level]);
        let digit_folds: Vec<Vec<H>> = (0..width)
            .map(|i| fold_polys(hq, &eq[level], gates, n, |g, kk| scalar_i64(hq, digits[(g * width + i) * n + kk])))
            .collect();
        let rem_folds: Vec<Vec<H>> = (0..2)
            .map(|b| fold_polys(hq, &eq[level], gates, n, |g, kk| hq.scalar_from_i128(rems[(g * 2 + b) * n + kk])))
            .collect();
        let val_folds: Vec<Vec<H>> = (0..2)
            .map(|b| fold_polys(hq, &eq[level], gates, n, |g, kk| hq.scalar_from_u128(vals[(g * 2 + b) * n + kk])))
            .collect();
        let zero = H::ZERO;
        let constants = LevelConstants::new(setup, level);
        linear.par_iter_mut().enumerate().for_each(|(kk, slot)| {
            let at: Vec<H> = digit_folds.iter().map(|fold| fold[kk]).collect();
            let bias = if kk == 0 { &bias_rho[level] } else { &zero };
            let term = linear_level(
                hq,
                &constants,
                &tau[3 * level..3 * level + 3],
                &at,
                &[rem_folds[0][kk], rem_folds[1][kk]],
                &[val_folds[0][kk], val_folds[1][kk]],
                bias,
                None,
            );
            *slot = hq.add(slot, &term);
        });

        // The products evk_{b,i}·W_i in the transform domain.
        for &u in set {
            let ntt = &ring.ntts[u];
            let modulus = &ntt.modulus;
            for i in 0..width {
                let key: Vec<Vec<u64>> = (0..2)
                    .map(|b| {
                        let mut poly = keys.evk[level].key[b][i][u * n..(u + 1) * n].to_vec();
                        ntt.forward_cyclic(&mut poly);
                        poly
                    })
                    .collect();
                let coords: Vec<Vec<u64>> = (0..D)
                    .map(|coord| {
                        let mut poly: Vec<u64> = digit_folds[i].iter().map(|value| value.0[u][coord]).collect();
                        ntt.forward_cyclic(&mut poly);
                        poly
                    })
                    .collect();
                let (k0, k1) = (on_l3[0].0[u], on_l3[1].0[u]);
                for point in 0..n {
                    let mut g = [0u64; D];
                    for coord in 0..D {
                        g[coord] =
                            modulus.add(modulus.mul(k0[coord], key[0][point]), modulus.mul(k1[coord], key[1][point]));
                    }
                    let w = [coords[0][point], coords[1][point], coords[2][point], coords[3][point]];
                    let product = Hq::mul_at(modulus, hq.c[u], &g, &w);
                    for coord in 0..D {
                        transform[u][point][coord] = modulus.add(transform[u][point][coord], product[coord]);
                    }
                }
            }
        }
    }

    // Back to coefficients, plus the linear part, halved.
    let mut out = linear;
    for (u, table) in transform.iter().enumerate() {
        let ntt = &ring.ntts[u];
        for coord in 0..D {
            let mut poly: Vec<u64> = table.iter().map(|entry| entry[coord]).collect();
            ntt.inverse_cyclic(&mut poly);
            for (slot, &value) in out.iter_mut().zip(&poly) {
                slot.0[u][coord] = ntt.modulus.add(slot.0[u][coord], value);
            }
        }
    }
    out.iter().map(|value| hq.halve(value)).collect()
}

/// The claims on the committed witness, in the protocol's order.
fn witness_claims(
    setup: &Setup,
    rho: &[H],
    digits: &[Vec<H>],
    rems: &[[H; 2]],
    vals: &[[H; 2]],
    points: &[Vec<H>],
    next: &[[H; 2]],
) -> Vec<WitnessClaim> {
    let mut claims = Vec::new();
    for level in 0..setup.levels() - 1 {
        let at_rho = rho[..setup.rho_bits(level)].to_vec();
        let mut push =
            |element, point: &Vec<H>, value| claims.push(WitnessClaim { level, element, point: point.clone(), value });
        for (i, value) in digits[level].iter().enumerate() {
            push(Element::Digit(i), &at_rho, *value);
        }
        for b in 0..2 {
            push(Element::Rem(b), &at_rho, rems[level][b]);
        }
        for b in 0..2 {
            push(Element::Val(b), &at_rho, vals[level][b]);
        }
        for b in 0..2 {
            push(Element::Val(b), &points[level + 1], next[level][b]);
        }
    }
    claims
}

/// The claims on the model, in the protocol's order.
fn model_claims(
    setup: &Setup,
    rho: &[H],
    points: &[Vec<H>],
    input_point: &[H],
    level_models: &[H],
    model0: &H,
    bias_rho: &[H],
    bias0: &H,
) -> Vec<WeightClaim> {
    let levels = setup.levels();
    let mut claims = Vec::new();
    for level in 0..levels {
        claims.push(WeightClaim {
            kind: ClaimKind::Dense { layer: level + 1 },
            outputs: rho[..setup.rho_bits(level)].to_vec(),
            inputs: points[level].clone(),
            value: level_models[level],
        });
    }
    let first = if setup.shape.layers[0].conv.is_some() { ClaimKind::Conv } else { ClaimKind::Dense { layer: 0 } };
    claims.push(WeightClaim { kind: first, outputs: points[0].clone(), inputs: input_point.to_vec(), value: *model0 });
    for level in 0..levels {
        claims.push(WeightClaim {
            kind: ClaimKind::Bias { layer: level + 1 },
            outputs: rho[..setup.rho_bits(level)].to_vec(),
            inputs: Vec::new(),
            value: bias_rho[level],
        });
    }
    claims.push(WeightClaim {
        kind: ClaimKind::Bias { layer: 0 },
        outputs: points[0].clone(),
        inputs: Vec::new(),
        value: *bias0,
    });
    claims
}

fn flatten_claims(digits: &[Vec<H>], rems: &[[H; 2]], vals: &[[H; 2]], bias_rho: &[H], sums: &[H]) -> Vec<H> {
    let mut out = Vec::new();
    for level in digits {
        out.extend_from_slice(level);
    }
    for pair in rems.iter().chain(vals) {
        out.extend_from_slice(pair);
    }
    out.extend_from_slice(bias_rho);
    out.extend_from_slice(sums);
    out
}

/// Proves that `trace.outputs` is the evaluation of `model` on
/// `trace.inputs` under `keys`. `weights_hint`: the model owner's commitment
/// when the setup has one.
pub fn prove(
    setup: &Setup,
    model: &Model,
    keys: &PublicKeys,
    trace: &Trace,
    weights_hint: Option<&FlockCommitHint>,
) -> Result<(Proof, Timings), String> {
    prove_with(setup, model, keys, trace, weights_hint, true)
}

/// As [`prove`]; without `check` a trace that violates the circuit still
/// yields a (false) proof, for tests of the verifier.
pub(crate) fn prove_with(
    setup: &Setup,
    model: &Model,
    keys: &PublicKeys,
    trace: &Trace,
    weights_hint: Option<&FlockCommitHint>,
    check: bool,
) -> Result<(Proof, Timings), String> {
    let start = Instant::now();
    let mut timings = Timings::default();
    let (hq, params, layout) = (&setup.hq, &setup.params, &setup.layout);
    let (n, levels) = (params.n, setup.levels());
    let mut transcript = Blake3Transcript::new();
    transcript.absorb_slice(&setup.statement_digest(keys, &trace.inputs, &trace.outputs));
    let weights_round0 = match (&setup.weights, weights_hint) {
        (Some((_, opener)), Some(hint)) => {
            Some(opener.bind_external_prover(&mut transcript, hint).map_err(|error| format!("{error:?}"))?)
        }
        (None, None) => None,
        _ => return Err("the model commitment does not match the setup".into()),
    };

    // 1. The commitment.
    let clock = Instant::now();
    let hint = setup.opener.commit(layout.build(trace)).map_err(|error| format!("commit: {error:?}"))?;
    let round0 = setup.opener.bind_external_prover(&mut transcript, &hint).map_err(|error| format!("{error:?}"))?;
    timings.commit = clock.elapsed().as_secs_f64();

    let rho_len = (0..levels).map(|level| setup.rho_bits(level)).max().expect("levels");
    let rho = hq.sample_vec(&mut transcript, rho_len);
    let tau_base = hq.sample(&mut transcript);
    let mut tau = vec![hq.one()];
    for _ in 1..3 * levels {
        tau.push(hq.mul(tau.last().expect("a power"), &tau_base));
    }

    // 2. The quotient.
    let clock = Instant::now();
    let eq: Vec<Vec<H>> = (0..levels).map(|level| hq.eq_table(&rho[..setup.rho_bits(level)])).collect();
    // a_l by position of the inputs of layer l + 1.
    let folded_rows: Vec<Vec<H>> =
        (0..levels).map(|level| weights::fold_rows(hq, model, level + 1, &eq[level])).collect();
    let bias_rho: Vec<H> =
        (0..levels).map(|level| weights::bias_mle(hq, model, level + 1, &rho[..setup.rho_bits(level)])).collect();
    let mut quotient = quotient(setup, keys, trace, &tau, &eq, &folded_rows, &bias_rho, model);
    let top = quotient.pop().expect("coefficients");
    if check && top != H::ZERO {
        return Err("the trace does not satisfy the circuit".into());
    }
    let quotient_state = match &setup.quotient {
        None => {
            hq.absorb(&mut transcript, &quotient);
            None
        }
        Some((quotient_layout, opener)) => {
            let hint = opener
                .commit(quotient_layout.build(&quotient))
                .map_err(|error| format!("the quotient commitment: {error:?}"))?;
            let round0 = opener.bind_external_prover(&mut transcript, &hint).map_err(|error| format!("{error:?}"))?;
            Some((hint, round0))
        }
    };
    timings.quotient = clock.elapsed().as_secs_f64();

    // 3. The hashes at α.
    let clock = Instant::now();
    let alpha = hq.sample(&mut transcript);
    let powers = Powers::new(hq, &alpha, n);
    let quotient_at = quotient_state.as_ref().map(|_| {
        let value = quotient
            .iter()
            .zip(&powers.all)
            .fold(H::ZERO, |acc, (coefficient, power)| hq.add(&acc, &hq.mul(coefficient, power)));
        hq.absorb(&mut transcript, &[value]);
        value
    });
    let row_lift = lift_all(&setup.crt, &powers.all);
    let folds = fold_columns(hint.rows(), LIMB_BITS, &row_lift);
    let column_hashes: Vec<H> = folds.par_iter().map(|fold| fold_to_h(hq, fold)).collect();
    let elements = layout.element_hashes(hq, &column_hashes);
    let inputs = hash_wires(hq, &powers, &trace.inputs);

    let (mut digits, mut rems, mut vals) = (Vec::new(), Vec::new(), Vec::new());
    for level in 0..levels - 1 {
        let level_layout = &layout.levels[level];
        let per = level_layout.set.len() + 4;
        let at = |slot: usize| -> H {
            (0..level_layout.gates)
                .fold(H::ZERO, |acc, g| hq.add(&acc, &hq.mul(&eq[level][g], &elements[level][g * per + slot])))
        };
        digits.push((0..level_layout.set.len()).map(&at).collect::<Vec<H>>());
        rems.push([at(level_layout.slot(Element::Rem(0))), at(level_layout.slot(Element::Rem(1)))]);
        vals.push([at(level_layout.slot(Element::Val(0))), at(level_layout.slot(Element::Val(1)))]);
    }

    // lc_l(α) by position.
    let mut tables: Vec<[Vec<H>; 2]> = Vec::new();
    for level in 0..levels {
        let data = &model.layers[level];
        let len = 1usize << data.out_bits;
        let (mut x0, mut x1) = (vec![H::ZERO; len], vec![H::ZERO; len]);
        if level == 0 {
            let eps = params.eps(0);
            let values: Vec<[H; 2]> = data
                .rows
                .par_iter()
                .zip(data.bias.par_iter())
                .map(|(row, &bias)| {
                    let mut value = [hq.mul_scalar(&hq.from_scalar(&hq.scalar_from_i128(bias)), &eps), H::ZERO];
                    for &(feature, weight) in row {
                        for b in 0..2 {
                            let term = hq.mul_small(&inputs[feature as usize * 2 + b], i64::from(weight));
                            value[b] = hq.add(&value[b], &term);
                        }
                    }
                    value
                })
                .collect();
            for (g, value) in values.iter().enumerate() {
                x0[data.out_pos[g] as usize] = value[0];
                x1[data.out_pos[g] as usize] = value[1];
            }
        } else {
            let level_layout = &layout.levels[level - 1];
            let per = level_layout.set.len() + 4;
            let eps = params.eps(level);
            for g in 0..level_layout.gates {
                let base = g * per + level_layout.slot(Element::Val(0));
                x0[data.out_pos[g] as usize] = hq.mul_scalar(&elements[level - 1][base], &eps);
                x1[data.out_pos[g] as usize] = hq.mul_scalar(&elements[level - 1][base + 1], &eps);
            }
        }
        tables.push([x0, x1]);
    }
    let forms: Vec<[H; 3]> = (0..levels).map(|level| setup.forms(&tau, level).0).collect();
    let sums: Vec<H> = (0..levels)
        .map(|level| {
            let [x0, x1] = &tables[level];
            (0..x0.len()).fold(H::ZERO, |acc, j| {
                hq.add(&acc, &hq.mul(&folded_rows[level][j], &form(hq, &forms[level], &x0[j], &x1[j])))
            })
        })
        .collect();
    hq.absorb(&mut transcript, &flatten_claims(&digits, &rems, &vals, &bias_rho, &sums));
    timings.hashing = clock.elapsed().as_secs_f64();

    // 4. The sumchecks.
    let clock = Instant::now();
    let mut level_proofs = Vec::new();
    let mut points: Vec<Vec<H>> = Vec::new();
    let mut folded_rows = folded_rows;
    for level in 0..levels {
        let [x0, x1] = std::mem::take(&mut tables[level]);
        let a = std::mem::take(&mut folded_rows[level]);
        let (rounds, point, finals) = prove_form(hq, &mut transcript, a, x0, x1, &forms[level]);
        let x = if level == 0 {
            [finals[1], finals[2]]
        } else {
            let level_layout = &layout.levels[level - 1];
            let per = level_layout.set.len() + 4;
            let value = |b: usize| -> H {
                let slot = level_layout.slot(Element::Val(b));
                let table: Vec<H> = (0..level_layout.gates).map(|g| elements[level - 1][g * per + slot]).collect();
                hq.mle(&table, &point)
            };
            [value(0), value(1)]
        };
        hq.absorb(&mut transcript, &[finals[0], x[0], x[1]]);
        level_proofs.push(LevelProof { rounds, model: finals[0], x });
        points.push(point);
    }
    let bias0 = weights::bias_mle(hq, model, 0, &points[0]);
    hq.absorb(&mut transcript, &[bias0]);
    let zeta = hq.sample(&mut transcript);
    let first_rows = weights::fold_rows(hq, model, 0, &hq.eq_table(&points[0]));
    let mut combined = vec![H::ZERO; 1 << model.in_bits];
    for (i, &position) in model.in_pos.iter().enumerate() {
        combined[position as usize] = hq.add(&inputs[2 * i], &hq.mul(&zeta, &inputs[2 * i + 1]));
    }
    let (input_rounds, input_point, finals) = prove_products(hq, &mut transcript, vec![(first_rows, combined)]);
    let model0 = finals[0].0;
    hq.absorb(&mut transcript, &[model0]);
    timings.sumchecks = clock.elapsed().as_secs_f64();

    // 5. The openings.
    let clock = Instant::now();
    let next: Vec<[H; 2]> = (1..levels).map(|level| level_proofs[level].x).collect();
    let claims = witness_claims(setup, &rho, &digits, &rems, &vals, &points, &next);
    let beta = hq.sample(&mut transcript);
    let (columns, _) = column_weights(hq, layout, &claims, &beta);
    let witness = prove_tensor(
        &setup.crt,
        &setup.opener,
        &hint,
        round0,
        &mut transcript,
        &row_lift,
        LIMB_BITS,
        &columns,
        &folds,
    )?;
    timings.witness_opening = clock.elapsed().as_secs_f64();

    let clock = Instant::now();
    let quotient = match (quotient_state, &setup.quotient, quotient_at) {
        (Some((quotient_hint, quotient_round0)), Some((quotient_layout, opener)), Some(value)) => {
            let folds = fold_columns(quotient_hint.rows(), LIMB_BITS, &row_lift);
            let opening = prove_tensor(
                &setup.crt,
                opener,
                &quotient_hint,
                quotient_round0,
                &mut transcript,
                &row_lift,
                LIMB_BITS,
                &quotient_layout.weights(hq),
                &folds,
            )?;
            Quotient::Committed { commitment: quotient_hint.commitment.clone(), value, opening }
        }
        _ => Quotient::Clear(quotient),
    };
    timings.quotient_opening = clock.elapsed().as_secs_f64();

    let clock = Instant::now();
    let level_models: Vec<H> = level_proofs.iter().map(|level| level.model).collect();
    let weights_proof = match (&setup.weights, weights_hint, weights_round0) {
        (Some((weight_layout, opener)), Some(weights_hint), Some(weights_round0)) => {
            let claims = model_claims(setup, &rho, &points, &input_point, &level_models, &model0, &bias_rho, &bias0);
            Some(weights::prove(
                hq,
                &setup.crt,
                model,
                weight_layout,
                opener,
                weights_hint,
                weights_round0,
                &mut transcript,
                &claims,
            )?)
        }
        _ => None,
    };
    timings.weights_opening = clock.elapsed().as_secs_f64();
    timings.total = start.elapsed().as_secs_f64();

    let proof = Proof {
        commitment: hint.commitment.clone(),
        quotient,
        digits,
        rems,
        vals,
        bias_rho,
        sums,
        levels: level_proofs,
        bias0,
        input_rounds,
        model0,
        witness,
        weights: weights_proof,
    };
    Ok((proof, timings))
}

/// Verifies a proof for the statement `(keys, inputs, outputs)` and, with a
/// committed model, the model owner's commitment.
pub fn verify(
    setup: &Setup,
    keys: &PublicKeys,
    inputs: &Wires,
    outputs: &Wires,
    weights_commitment: Option<&Commitment>,
    proof: &Proof,
) -> Result<(), String> {
    let (hq, params, layout) = (&setup.hq, &setup.params, &setup.layout);
    let (n, levels) = (params.n, setup.levels());
    let shape = &setup.shape;
    // The shapes of the statement and of the proof.
    if inputs.gates != shape.layers[0].n_in || inputs.comps != 2 || inputs.set != params.levels[0] {
        return Err("inputs of the wrong shape".into());
    }
    if outputs.gates != shape.layers[levels].n_out || outputs.comps != 3 || outputs.set != params.levels[levels - 1] {
        return Err("outputs of the wrong shape".into());
    }
    let quotient_formed = match (&proof.quotient, &setup.quotient) {
        (Quotient::Clear(coefficients), None) => coefficients.len() == n - 1,
        (Quotient::Committed { .. }, Some(_)) => true,
        _ => false,
    };
    let well_formed = quotient_formed
        && proof.digits.len() == levels - 1
        && proof.rems.len() == levels - 1
        && proof.vals.len() == levels - 1
        && proof.digits.iter().zip(&layout.levels).all(|(digits, level)| digits.len() == level.set.len())
        && proof.bias_rho.len() == levels
        && proof.sums.len() == levels
        && proof.levels.len() == levels;
    if !well_formed {
        return Err("a malformed proof".into());
    }

    let mut transcript = Blake3Transcript::new();
    transcript.absorb_slice(&setup.statement_digest(keys, inputs, outputs));
    let weights_round0 = match (&setup.weights, weights_commitment, &proof.weights) {
        (Some((_, opener)), Some(commitment), Some(weights_proof)) => Some(
            opener
                .bind_external_verifier(&mut transcript, commitment, &weights_proof.opening.proof)
                .map_err(|error| format!("{error:?}"))?,
        ),
        (None, None, None) => None,
        _ => return Err("the model commitment does not match the setup".into()),
    };
    let round0 = setup
        .opener
        .bind_external_verifier(&mut transcript, &proof.commitment, &proof.witness.proof)
        .map_err(|error| format!("{error:?}"))?;

    let rho_len = (0..levels).map(|level| setup.rho_bits(level)).max().expect("levels");
    let rho = hq.sample_vec(&mut transcript, rho_len);
    let tau_base = hq.sample(&mut transcript);
    let mut tau = vec![hq.one()];
    for _ in 1..3 * levels {
        tau.push(hq.mul(tau.last().expect("a power"), &tau_base));
    }
    let quotient_round0 = match (&proof.quotient, &setup.quotient) {
        (Quotient::Committed { commitment, opening, .. }, Some((_, opener))) => Some(
            opener
                .bind_external_verifier(&mut transcript, commitment, &opening.proof)
                .map_err(|error| format!("{error:?}"))?,
        ),
        (Quotient::Clear(coefficients), _) => {
            hq.absorb(&mut transcript, coefficients);
            None
        }
        _ => return Err("a malformed proof".into()),
    };
    let alpha = hq.sample(&mut transcript);
    let powers = Powers::new(hq, &alpha, n);
    if let Quotient::Committed { value, .. } = &proof.quotient {
        hq.absorb(&mut transcript, &[*value]);
    }
    hq.absorb(&mut transcript, &flatten_claims(&proof.digits, &proof.rems, &proof.vals, &proof.bias_rho, &proof.sums));

    // T(α) = (α^N + 1)·Q(α).
    let sigma = sum(hq, &powers.all);
    let mut total = sum(hq, &proof.sums);
    for level in 0..levels {
        let eq = hq.eq_table(&rho[..setup.rho_bits(level)]);
        if level + 1 == levels {
            let hashes = hash_wires(hq, &powers, outputs);
            let eps = params.eps(level);
            for c in 0..3 {
                let mut term = H::ZERO;
                for g in 0..outputs.gates {
                    term = hq.sub(&term, &hq.mul(&eq[g], &hashes[g * 3 + c]));
                }
                if c == 0 {
                    term = hq.add(&term, &hq.mul_scalar(&proof.bias_rho[level], &eps));
                }
                total = hq.add(&total, &hq.mul(&tau[3 * level + c], &term));
            }
            continue;
        }
        let level_layout = &layout.levels[level];
        let mass = sum(hq, &eq[..level_layout.gates]);
        let shift = hq.mul(&sigma, &mass);
        let unshift =
            |value: &H, bits: u32| hq.sub(value, &hq.mul_scalar(&shift, &hq.scalar_from_u128(1u128 << (bits - 1))));
        let digits: Vec<H> = proof.digits[level].iter().map(|value| unshift(value, level_layout.u_ks)).collect();
        let rems =
            [unshift(&proof.rems[level][0], level_layout.u_rs), unshift(&proof.rems[level][1], level_layout.u_rs)];
        let key = hash_key(setup, &powers, keys, level);
        let term = linear_level(
            hq,
            &LevelConstants::new(setup, level),
            &tau[3 * level..3 * level + 3],
            &digits,
            &rems,
            &proof.vals[level],
            &proof.bias_rho[level],
            Some(&key),
        );
        total = hq.add(&total, &term);
    }
    let q_at = match &proof.quotient {
        Quotient::Clear(coefficients) => coefficients
            .iter()
            .zip(&powers.all)
            .fold(H::ZERO, |acc, (coefficient, power)| hq.add(&acc, &hq.mul(coefficient, power))),
        Quotient::Committed { value, .. } => *value,
    };
    let vanishing = hq.add(&hq.mul(&powers.all[n - 1], &alpha), &hq.one());
    if total != hq.mul(&vanishing, &q_at) {
        return Err("the combined congruence fails at the evaluation point".into());
    }

    // The sumchecks.
    let mut points: Vec<Vec<H>> = Vec::new();
    for level in 0..levels {
        let level_proof = &proof.levels[level];
        let (last, point) =
            verify_rounds(hq, &mut transcript, proof.sums[level], &level_proof.rounds, shape.layers[level].out_bits)
                .ok_or("a malformed level sumcheck")?;
        hq.absorb(&mut transcript, &[level_proof.model, level_proof.x[0], level_proof.x[1]]);
        let x = if level == 0 {
            level_proof.x
        } else {
            let eps = params.eps(level);
            [hq.mul_scalar(&level_proof.x[0], &eps), hq.mul_scalar(&level_proof.x[1], &eps)]
        };
        let k = setup.forms(&tau, level).0;
        if last != hq.mul(&level_proof.model, &form(hq, &k, &x[0], &x[1])) {
            return Err(format!("the sumcheck of level {level} does not end in its claims"));
        }
        points.push(point);
    }
    hq.absorb(&mut transcript, &[proof.bias0]);
    let zeta = hq.sample(&mut transcript);
    let first = &proof.levels[0].x;
    let claim = hq.sub(&hq.add(&first[0], &hq.mul(&zeta, &first[1])), &hq.mul_scalar(&proof.bias0, &params.eps(0)));
    let (last, input_point) = verify_rounds(hq, &mut transcript, claim, &proof.input_rounds, shape.in_bits)
        .ok_or("a malformed input sumcheck")?;
    hq.absorb(&mut transcript, &[proof.model0]);
    let hashes = hash_wires(hq, &powers, inputs);
    let eq = hq.eq_table(&input_point);
    let mut at = H::ZERO;
    for (i, &position) in shape.in_pos.iter().enumerate() {
        let value = hq.add(&hashes[2 * i], &hq.mul(&zeta, &hashes[2 * i + 1]));
        at = hq.add(&at, &hq.mul(&eq[position as usize], &value));
    }
    if last != hq.mul(&proof.model0, &at) {
        return Err("the input sumcheck does not end in the inputs".into());
    }

    // The openings.
    let next: Vec<[H; 2]> = (1..levels).map(|level| proof.levels[level].x).collect();
    let claims = witness_claims(setup, &rho, &proof.digits, &proof.rems, &proof.vals, &points, &next);
    let beta = hq.sample(&mut transcript);
    let (columns, value) = column_weights(hq, layout, &claims, &beta);
    verify_tensor(
        hq,
        &setup.crt,
        &setup.opener,
        &proof.commitment,
        round0,
        &mut transcript,
        &powers.all,
        LIMB_BITS,
        &columns,
        &value,
        &proof.witness,
    )?;
    if let (Quotient::Committed { commitment, value, opening }, Some((quotient_layout, opener)), Some(round0)) =
        (&proof.quotient, &setup.quotient, quotient_round0)
    {
        verify_tensor(
            hq,
            &setup.crt,
            opener,
            commitment,
            round0,
            &mut transcript,
            &powers.all,
            LIMB_BITS,
            &quotient_layout.weights(hq),
            value,
            opening,
        )?;
    }

    let level_models: Vec<H> = proof.levels.iter().map(|level| level.model).collect();
    let claims =
        model_claims(setup, &rho, &points, &input_point, &level_models, &proof.model0, &proof.bias_rho, &proof.bias0);
    match (&setup.weights, weights_commitment, &proof.weights, weights_round0) {
        (Some((weight_layout, opener)), Some(commitment), Some(weights_proof), Some(weights_round0)) => {
            weights::verify(
                hq,
                &setup.crt,
                shape,
                weight_layout,
                opener,
                commitment,
                weights_round0,
                &mut transcript,
                &claims,
                weights_proof,
            )
        }
        _ => {
            for (index, claim) in claims.iter().enumerate() {
                if weights::evaluate(hq, shape, claim) != claim.value {
                    return Err(format!("model claim {index} is false"));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circuit::tests::small_instance;
    use crate::network::Net;
    use crate::params::Rescale;

    fn two_level_dense(rescale: Rescale) -> (crate::ckks::Scheme, Model, Trace) {
        let net = Net::synthetic("t", &[6, 5, 4, 3], 3, 8, 1);
        let (delta_in, deltas, min_bits) = match rescale {
            Rescale::Standard => (26.0, vec![17.0], 40.0),
            Rescale::Rational => (22.0, vec![16.0], 33.0),
        };
        let (_, scheme, model, trace) = small_instance(net, 256, delta_in, deltas, min_bits, rescale, 8, 3.2);
        (scheme, model, trace)
    }

    #[test]
    fn a_public_model_proves_and_false_statements_fail() {
        for (rescale, committed_quotient) in
            [(Rescale::Standard, false), (Rescale::Rational, false), (Rescale::Standard, true)]
        {
            let (scheme, model, trace) = two_level_dense(rescale);
            let options =
                Options { committed_model: false, committed_quotient, ligerito: BitZLigerito::Fast, target_bits: 100 };
            let setup = Setup::with_options(&scheme.params, &model, &options).unwrap();
            let keys = &scheme.public;
            let (proof, _) = prove(&setup, &model, keys, &trace, None).unwrap();
            verify(&setup, keys, &trace.inputs, &trace.outputs, None, &proof).unwrap();
            let size = proof.size(&setup.hq);
            assert!(size.total() > size.quotient && size.weights_opening == 0);

            // Another output, another input.
            let mut outputs = trace.outputs.clone();
            outputs.data[3] ^= 1;
            assert!(verify(&setup, keys, &trace.inputs, &outputs, None, &proof).is_err());
            let mut inputs = trace.inputs.clone();
            inputs.data[7] ^= 1;
            assert!(verify(&setup, keys, &inputs, &trace.outputs, None, &proof).is_err());

            // A proof made for a false statement, by the honest algorithm:
            // the output differs from the evaluation in one coefficient.
            let mut wrong = trace.clone();
            wrong.outputs.data[3] = wrong.outputs.data[3].wrapping_add(1) % scheme.params.primes[wrong.outputs.set[0]];
            let (forged, _) = prove_with(&setup, &model, keys, &wrong, None, false).unwrap();
            assert!(verify(&setup, keys, &wrong.inputs, &wrong.outputs, None, &forged).is_err());

            // A witness that violates the key switch: one digit off by one.
            let mut wrong = trace.clone();
            wrong.digits[0][5] += 1;
            assert!(prove(&setup, &model, keys, &wrong, None).is_err());
            let (forged, _) = prove_with(&setup, &model, keys, &wrong, None, false).unwrap();
            assert!(verify(&setup, keys, &wrong.inputs, &wrong.outputs, None, &forged).is_err());

            // Tampered messages.
            let one = setup.hq.one();
            let bump = |value: &mut H| *value = setup.hq.add(value, &one);
            let mut tampered = proof.clone();
            match &mut tampered.quotient {
                Quotient::Clear(coefficients) => bump(&mut coefficients[5]),
                Quotient::Committed { value, .. } => bump(value),
            }
            assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
            // A quotient in the other form than the setup's.
            if committed_quotient {
                let mut tampered = proof.clone();
                tampered.quotient = Quotient::Clear(vec![H::ZERO; scheme.params.n - 1]);
                assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
            }
            assert_eq!(matches!(proof.quotient, Quotient::Committed { .. }), committed_quotient);
            let mut tampered = proof.clone();
            bump(&mut tampered.vals[0][1]);
            assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
            let mut tampered = proof.clone();
            bump(&mut tampered.levels[1].x[0]);
            assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
            let mut tampered = proof.clone();
            bump(&mut tampered.levels[0].model);
            assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
            let mut tampered = proof.clone();
            bump(&mut tampered.bias_rho[1]);
            assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, None, &tampered).is_err());
        }
    }

    #[test]
    fn a_committed_convolutional_model_proves() {
        let net = Net::synthetic_conv("c", 2, 6, 3, 3, 2, 1, &[5, 3], 3, 6, 7);
        let (net, scheme, model, trace) = small_instance(net, 256, 26.0, vec![17.0], 40.0, Rescale::Standard, 6, 3.2);
        let setup = Setup::new(&scheme.params, &model, true, 100).unwrap();
        let keys = &scheme.public;
        let hint = setup.commit_model(&model).unwrap();
        let (proof, _) = prove(&setup, &model, keys, &trace, Some(&hint)).unwrap();
        verify(&setup, keys, &trace.inputs, &trace.outputs, Some(&hint.commitment), &proof).unwrap();
        assert!(proof.size(&setup.hq).weights_opening > 0);

        // The same proof against the commitment of another model.
        let mut other = model.clone();
        other.layers[1].rows[0][0].1 += 1;
        let other_hint = setup.commit_model(&other).unwrap();
        assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, Some(&other_hint.commitment), &proof).is_err());
        // The honest algorithm on the other model's commitment: the trace
        // was evaluated on `model`, so the claims on the model are false.
        let (forged, _) = prove_with(&setup, &model, keys, &trace, Some(&other_hint), false).unwrap();
        assert!(verify(&setup, keys, &trace.inputs, &trace.outputs, Some(&other_hint.commitment), &forged).is_err());
        let _ = net;
    }

    #[test]
    fn three_levels_prove() {
        let net = Net::synthetic_conv("c", 1, 6, 2, 3, 2, 1, &[5, 4, 3], 2, 6, 7);
        let (_, scheme, model, trace) =
            small_instance(net, 256, 25.0, vec![25.0, 19.0], 33.0, Rescale::Standard, 6, 0.0);
        for committed in [false, true] {
            let setup = Setup::new(&scheme.params, &model, committed, 100).unwrap();
            let hint = if committed { Some(setup.commit_model(&model).unwrap()) } else { None };
            let (proof, _) = prove(&setup, &model, &scheme.public, &trace, hint.as_ref()).unwrap();
            let commitment = hint.as_ref().map(|hint| &hint.commitment);
            verify(&setup, &scheme.public, &trace.inputs, &trace.outputs, commitment, &proof).unwrap();
            let mut tampered = proof.clone();
            tampered.levels[2].x[1] = setup.hq.add(&tampered.levels[2].x[1], &setup.hq.one());
            assert!(verify(&setup, &scheme.public, &trace.inputs, &trace.outputs, commitment, &tampered).is_err());
        }
    }
}
