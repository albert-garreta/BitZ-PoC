//! Fractional-sum GKR over the runtime prime field.
//!
//! Proves the root of a binary tree of fractions `p/q` whose leaves are
//! `(p_i, q_i)` and whose inner nodes add their children as fractions:
//!
//! ```text
//!   p_k[x] = p_{k+1}[x] · q_{k+1}[x + 2^k] + p_{k+1}[x + 2^k] · q_{k+1}[x]
//!   q_k[x] = q_{k+1}[x] · q_{k+1}[x + 2^k]
//! ```
//!
//! so the root is `(P, Q)` with `P / Q = Σ_i p_i / q_i` whenever every `q_i`
//! is nonzero (Papini–Häböck, "Improving logarithmic derivative lookups using
//! GKR"). Layer `k` holds `2^k` nodes; a node's two children differ in the
//! child layer's top coordinate, so every layer transition appends one
//! coordinate at the top and the leaf point comes out low-coordinate-first,
//! the order of every other multilinear point in this crate.
//!
//! Layer transition `k → k+1` (for `k ≥ 1`): given claims `p̃_k(ρ) = a`,
//! `q̃_k(ρ) = b`, draw `λ` and run one cubic sumcheck over `x ∈ {0,1}^k` of
//!
//! ```text
//!   eq(ρ, x) · ( p_L q_R + p_R q_L + λ · q_L q_R )(x)  =  a + λ b,
//! ```
//!
//! with `p_L(x) = p_{k+1}(x, 0)`, `p_R(x) = p_{k+1}(x, 1)` (and likewise for
//! `q`). The prover then sends the four child values at the sumcheck point
//! `s`, the verifier checks the terminal identity, draws `c`, and continues
//! with `p̃_{k+1}(s, c) = p_L(s) + c (p_R(s) − p_L(s))` (likewise `q`). The
//! root layer (`k = 0`) has no sumcheck: the prover sends the two children
//! and the verifier checks the fraction sum directly.
//!
//! Every round uses the crate's coefficient-form [`SumcheckProof`] transcript
//! schedule (absorb the full round polynomial, then draw the challenge).
//!
//! The prover splits the eq factor off each round ([`layer_sumcheck`]): it
//! sums two evaluations of a quadratic per pair, with delayed reduction, and
//! never builds or folds an eq table of the layer. The witness tree's
//! leaves have unit numerators, which the last transition exploits.

use field::{BatchMulAcc, FieldOps, MergeAccumulator, Reduce, RingOps};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::{
    piop::spartan::{SpartanField, absorb_field_elements, squeeze_field},
    sumcheck::{
        SumcheckError, SumcheckProof, UngrindedRoundBoundary, proof::eq_eval,
        proof::validate_field_elements,
    },
    transcript::traits::Transcript,
};

use super::LookupError;

/// Below this many pairs a round runs sequentially.
pub(crate) const PARALLEL_PAIRS: usize = 1 << 12;

/// One layer transition of a fractional-sum GKR proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GkrLayerProof<F> {
    /// The layer sumcheck (`k` cubic rounds; empty for the root layer).
    pub sumcheck: SumcheckProof<F, 4>,
    /// `[p_L(s), p_R(s), q_L(s), q_R(s)]` at the sumcheck point `s`.
    pub children: [F; 4],
}

/// A fractional-sum GKR proof for a tree with `depth` leaf variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FractionalGkrProof<F> {
    /// The root fraction `(P, Q)`.
    pub root: [F; 2],
    /// One transition per layer, root first (`depth` entries).
    pub layers: Vec<GkrLayerProof<F>>,
}

impl<F> FractionalGkrProof<F> {
    /// Number of field elements the proof carries.
    pub fn payload_elements(&self) -> usize {
        2 + self
            .layers
            .iter()
            .map(|layer| 4 + 4 * layer.sumcheck.round_polynomials.len())
            .sum::<usize>()
    }
}

/// The claim a fractional-sum GKR leaves on its leaf MLEs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafClaim<F> {
    /// Low-coordinate-first point of `depth` coordinates.
    pub point: Vec<F>,
    /// `p̃(point)`.
    pub numerator: F,
    /// `q̃(point)`.
    pub denominator: F,
}

/// The equality table `eq(point, x)` over `x ∈ {0,1}^len`, low coordinate
/// first (bit `j` of the index is coordinate `j`).
pub fn eq_table<F: SpartanField>(point: &[F], cfg: &F::Config) -> Vec<F> {
    let mut table = Vec::with_capacity(1usize << point.len());
    table.push(cfg.one());
    for coordinate in point {
        let len = table.len();
        let one_minus = cfg.sub(&cfg.one(), coordinate);
        table.resize(len * 2, cfg.zero());
        let (low, high) = table.split_at_mut(len);
        let step = |(lo, hi): (&mut F, &mut F)| {
            *hi = cfg.mul(lo, coordinate);
            *lo = cfg.mul(lo, &one_minus);
        };
        #[cfg(feature = "parallel")]
        if len >= PARALLEL_PAIRS {
            low.par_iter_mut().zip(high.par_iter_mut()).for_each(step);
            continue;
        }
        low.iter_mut().zip(high.iter_mut()).for_each(step);
    }
    table
}

/// `Σ_x eq(point, x) · values[x]` for a table of `2^point.len()` entries.
pub fn evaluate_mle<F: SpartanField>(values: &[F], point: &[F], cfg: &F::Config) -> F {
    debug_assert_eq!(values.len(), 1usize << point.len());
    let eq = eq_table(point, cfg);
    let [sum] = accumulate::<F, 1>(values.len(), cfg, |acc, x| {
        cfg.mul_acc(&mut acc[0], &eq[x], &values[x]);
    });
    sum
}

/// The delayed-reduction accumulator of the field's products.
type Acc<F> = <<F as SpartanField>::Config as BatchMulAcc<F>>::Accumulator;

/// `N` sums of products over `0..len`, each reduced once: `contribution(acc,
/// j)` adds index `j`'s products with [`BatchMulAcc::mul_acc`]. Parallel
/// above [`PARALLEL_PAIRS`].
pub(crate) fn accumulate<F: SpartanField, const N: usize>(
    len: usize,
    cfg: &F::Config,
    contribution: impl Fn(&mut [Acc<F>; N], usize) + Sync,
) -> [F; N] {
    let zero = || -> [Acc<F>; N] { std::array::from_fn(|_| Acc::<F>::zero()) };
    #[cfg(feature = "parallel")]
    if len >= PARALLEL_PAIRS {
        let sums = (0..len)
            .into_par_iter()
            .fold(zero, |mut acc, j| {
                contribution(&mut acc, j);
                acc
            })
            .reduce(zero, |mut left, right| {
                for (l, r) in left.iter_mut().zip(&right) {
                    l.merge_assign(r);
                }
                left
            });
        return sums.map(|acc| cfg.reduce(acc));
    }
    let mut acc = zero();
    for j in 0..len {
        contribution(&mut acc, j);
    }
    acc.map(|acc| cfg.reduce(acc))
}

/// `a·b + c·d` with one reduction.
#[inline(always)]
fn cross_product<F: SpartanField>(a: &F, b: &F, c: &F, d: &F, cfg: &F::Config) -> F {
    let mut acc = Acc::<F>::zero();
    cfg.mul_acc(&mut acc, a, b);
    cfg.mul_acc(&mut acc, c, d);
    cfg.reduce(acc)
}

/// Inverses of every nonzero value (`None` for zero), with one field
/// inversion (Montgomery's trick).
fn invert_all<F: SpartanField>(values: &[F], cfg: &F::Config) -> Vec<Option<F>> {
    let mut prefix = Vec::with_capacity(values.len());
    let mut running = cfg.one();
    for value in values {
        prefix.push(running);
        if !F::is_zero(value) {
            running = cfg.mul(&running, value);
        }
    }
    let inverse = cfg.inverse_ct(&running);
    let mut inverse = *inverse.value();
    let mut out = vec![None; values.len()];
    for (j, value) in values.iter().enumerate().rev() {
        if F::is_zero(value) {
            continue;
        }
        out[j] = Some(cfg.mul(&inverse, &prefix[j]));
        inverse = cfg.mul(&inverse, value);
    }
    out
}

/// The layers of a fraction tree, leaves last: `layers[k]` has `2^k` nodes.
/// With `unit_numerators` (every leaf numerator is one) the leaves' parents
/// add their children's denominators.
struct FractionTree<F> {
    numerators: Vec<Vec<F>>,
    denominators: Vec<Vec<F>>,
}

impl<F: SpartanField> FractionTree<F> {
    fn build(numerators: Vec<F>, denominators: Vec<F>, unit_numerators: bool, cfg: &F::Config) -> Self {
        let depth = numerators.len().trailing_zeros() as usize;
        let mut nums = vec![Vec::new(); depth + 1];
        let mut dens = vec![Vec::new(); depth + 1];
        nums[depth] = numerators;
        dens[depth] = denominators;
        for k in (0..depth).rev() {
            let half = 1usize << k;
            let unit = unit_numerators && k + 1 == depth;
            let (child_p, child_q) = (&nums[k + 1], &dens[k + 1]);
            let combine = |x: usize| -> (F, F) {
                let (ql, qr) = (child_q[x], child_q[x + half]);
                let p = if unit {
                    cfg.add(&ql, &qr)
                } else {
                    cross_product(&child_p[x], &qr, &child_p[x + half], &ql, cfg)
                };
                (p, cfg.mul(&ql, &qr))
            };
            #[cfg(feature = "parallel")]
            let (p, q): (Vec<F>, Vec<F>) = if half >= PARALLEL_PAIRS {
                (0..half).into_par_iter().map(combine).unzip()
            } else {
                (0..half).map(combine).unzip()
            };
            #[cfg(not(feature = "parallel"))]
            let (p, q): (Vec<F>, Vec<F>) = (0..half).map(combine).unzip();
            nums[k] = p;
            dens[k] = q;
        }
        Self {
            numerators: nums,
            denominators: dens,
        }
    }
}

fn fold_in_place<F: SpartanField>(table: &mut Vec<F>, challenge: &F, cfg: &F::Config) {
    let half = table.len() / 2;
    let fold = |j: usize, src: &[F]| -> F {
        let (a, b) = (src[2 * j], src[2 * j + 1]);
        cfg.add(&a, &cfg.mul(challenge, &cfg.sub(&b, &a)))
    };
    #[cfg(feature = "parallel")]
    if half >= PARALLEL_PAIRS {
        let folded: Vec<F> = (0..half).into_par_iter().map(|j| fold(j, table)).collect();
        *table = folded;
        return;
    }
    for j in 0..half {
        table[j] = fold(j, table);
    }
    table.truncate(half);
}

/// `eq(ρ_{>j+1}, ·)` from `eq(ρ_{>j}, ·)`: sum out the lowest coordinate.
fn shrink_eq<F: SpartanField>(table: &mut Vec<F>, cfg: &F::Config) {
    let half = table.len() / 2;
    for j in 0..half {
        table[j] = cfg.add(&table[2 * j], &table[2 * j + 1]);
    }
    table.truncate(half);
}

/// The sumcheck of one layer transition (`k = ρ.len() ≥ 1` cubic rounds) of
///
/// ```text
///   Σ_x eq(ρ, x) · h(x),    h = p_L q_R + p_R q_L + λ q_L q_R,
/// ```
///
/// with the eq factor split off. Round `j`'s polynomial is
/// `C_j · eq(ρ_j, t) · g_j(t)`, where `C_j = eq(ρ_{<j}, s_{<j})` is a scalar
/// and `g_j(t) = Σ_{x'} eq(ρ_{>j}, x') · h(s_{<j}, t, x')` is quadratic. The
/// prover sums `g_j(0)` and the leading coefficient `g_j(∞)` and derives
/// `g_j(1)` from the running claim `C_j · ((1 − ρ_j) g_j(0) + ρ_j g_j(1))`
/// (summing it too when `ρ_j = 0`); the polynomial it sends is the same as
/// a direct evaluation of the cubic would give. With `unit_numerators`
/// (`p_L = p_R = 1`, the witness tree's leaves) `h = q_L + q_R + λ q_L q_R`.
#[allow(clippy::type_complexity)]
pub(super) fn layer_sumcheck<F: SpartanField>(
    transcript: &mut impl Transcript,
    rho: &[F],
    lambda: &F,
    claim: F,
    children: [Vec<F>; 4],
    unit_numerators: bool,
    cfg: &F::Config,
) -> Result<(SumcheckProof<F, 4>, Vec<F>, [F; 4]), LookupError> {
    let k = rho.len();
    let [mut pl, mut pr, mut ql, mut qr] = children;
    let inverses = invert_all(rho, cfg);
    let mut eq_rest = eq_table(&rho[1..], cfg);
    let mut scale = cfg.one();
    let mut reduced = claim;
    let mut rounds = Vec::with_capacity(k);
    let mut point = Vec::with_capacity(k);
    for j in 0..k {
        let pairs = eq_rest.len();
        let direct_one = inverses[j].is_none();
        // [A(0), B(0), A(∞), B(∞), A(1), B(1)] with h = A + λ B.
        let sums: [F; 6] = if unit_numerators {
            accumulate::<F, 6>(pairs, cfg, |acc, i| {
                let e = &eq_rest[i];
                let (ql0, ql1, qr0, qr1) = (ql[2 * i], ql[2 * i + 1], qr[2 * i], qr[2 * i + 1]);
                let (dql, dqr) = (cfg.sub(&ql1, &ql0), cfg.sub(&qr1, &qr0));
                cfg.mul_acc(&mut acc[0], e, &cfg.add(&ql0, &qr0));
                cfg.mul_acc(&mut acc[1], e, &cfg.mul(&ql0, &qr0));
                cfg.mul_acc(&mut acc[3], e, &cfg.mul(&dql, &dqr));
                if direct_one {
                    cfg.mul_acc(&mut acc[4], e, &cfg.add(&ql1, &qr1));
                    cfg.mul_acc(&mut acc[5], e, &cfg.mul(&ql1, &qr1));
                }
            })
        } else {
            accumulate::<F, 6>(pairs, cfg, |acc, i| {
                let e = &eq_rest[i];
                let (pl0, pl1, pr0, pr1) = (pl[2 * i], pl[2 * i + 1], pr[2 * i], pr[2 * i + 1]);
                let (ql0, ql1, qr0, qr1) = (ql[2 * i], ql[2 * i + 1], qr[2 * i], qr[2 * i + 1]);
                let (dpl, dpr) = (cfg.sub(&pl1, &pl0), cfg.sub(&pr1, &pr0));
                let (dql, dqr) = (cfg.sub(&ql1, &ql0), cfg.sub(&qr1, &qr0));
                let cross = |a: &F, b: &F, c: &F, d: &F| cross_product(a, b, c, d, cfg);
                cfg.mul_acc(&mut acc[0], e, &cross(&pl0, &qr0, &pr0, &ql0));
                cfg.mul_acc(&mut acc[1], e, &cfg.mul(&ql0, &qr0));
                cfg.mul_acc(&mut acc[2], e, &cross(&dpl, &dqr, &dpr, &dql));
                cfg.mul_acc(&mut acc[3], e, &cfg.mul(&dql, &dqr));
                if direct_one {
                    cfg.mul_acc(&mut acc[4], e, &cross(&pl1, &qr1, &pr1, &ql1));
                    cfg.mul_acc(&mut acc[5], e, &cfg.mul(&ql1, &qr1));
                }
            })
        };
        let combine = |a: &F, b: &F| cfg.add(a, &cfg.mul(lambda, b));
        let g0 = combine(&sums[0], &sums[1]);
        let g2 = combine(&sums[2], &sums[3]);
        let one_minus_rho = cfg.sub(&cfg.one(), &rho[j]);
        let g_at_one = match &inverses[j] {
            Some(inverse) => cfg.mul(&cfg.sub(&reduced, &cfg.mul(&one_minus_rho, &g0)), inverse),
            None => combine(&sums[4], &sums[5]),
        };
        let g1 = cfg.sub(&cfg.sub(&g_at_one, &g0), &g2);
        // eq(ρ_j, t) = e0 + e1 t.
        let (e0, e1) = (one_minus_rho, cfg.sub(&cfg.add(&rho[j], &rho[j]), &cfg.one()));
        let coefficients = [
            cfg.mul(&scale, &cfg.mul(&e0, &g0)),
            cfg.mul(&scale, &cfg.add(&cfg.mul(&e0, &g1), &cfg.mul(&e1, &g0))),
            cfg.mul(&scale, &cfg.add(&cfg.mul(&e0, &g2), &cfg.mul(&e1, &g1))),
            cfg.mul(&scale, &cfg.mul(&e1, &g2)),
        ];
        absorb_field_elements(transcript, &coefficients, cfg);
        let challenge: F = squeeze_field(transcript, cfg)?;
        reduced = cfg.add(&g0, &cfg.mul(&challenge, &cfg.add(&g1, &cfg.mul(&challenge, &g2))));
        scale = cfg.mul(&scale, &cfg.add(&e0, &cfg.mul(&e1, &challenge)));
        fold_in_place(&mut ql, &challenge, cfg);
        fold_in_place(&mut qr, &challenge, cfg);
        if !unit_numerators {
            fold_in_place(&mut pl, &challenge, cfg);
            fold_in_place(&mut pr, &challenge, cfg);
        }
        if j + 1 < k {
            shrink_eq(&mut eq_rest, cfg);
        }
        rounds.push(coefficients);
        point.push(challenge);
    }
    let children = if unit_numerators {
        [cfg.one(), cfg.one(), ql[0], qr[0]]
    } else {
        [pl[0], pr[0], ql[0], qr[0]]
    };
    Ok((
        SumcheckProof {
            round_polynomials: rounds,
        },
        point,
        children,
    ))
}

/// Proves the root of the fraction tree with the given leaves (a power of
/// two of them). Absorbs the root, then runs every layer transition.
pub fn prove_fractional_sum<F: SpartanField>(
    transcript: &mut impl Transcript,
    numerators: Vec<F>,
    denominators: Vec<F>,
    cfg: &F::Config,
) -> Result<(FractionalGkrProof<F>, LeafClaim<F>), LookupError> {
    if numerators.len() != denominators.len() || !numerators.len().is_power_of_two() {
        return Err(LookupError::InvalidShape);
    }
    let depth = numerators.len().trailing_zeros() as usize;
    if depth == 0 {
        return Err(LookupError::InvalidShape);
    }
    let one = cfg.one();
    let unit_numerators = numerators.iter().all(|p| *p == one);
    let tree = {
        let _scope = tracing::info_span!("lookup:gkr_tree").entered();
        FractionTree::build(numerators, denominators, unit_numerators, cfg)
    };
    let _scope = tracing::info_span!("lookup:gkr_layers").entered();
    let root = [tree.numerators[0][0], tree.denominators[0][0]];
    absorb_field_elements(transcript, &root, cfg);

    let mut point: Vec<F> = Vec::new();
    let mut claim_p = root[0];
    let mut claim_q = root[1];
    let mut layers = Vec::with_capacity(depth);
    for k in 0..depth {
        let half = 1usize << k;
        let (child_p, child_q) = (&tree.numerators[k + 1], &tree.denominators[k + 1]);
        let (sumcheck, s, children) = if k == 0 {
            let children = [child_p[0], child_p[1], child_q[0], child_q[1]];
            (
                SumcheckProof {
                    round_polynomials: Vec::new(),
                },
                Vec::new(),
                children,
            )
        } else {
            let lambda: F = squeeze_field(transcript, cfg)?;
            let claim = cfg.add(&claim_p, &cfg.mul(&lambda, &claim_q));
            let unit = unit_numerators && k + 1 == depth;
            let tables = if unit {
                [Vec::new(), Vec::new(), child_q[..half].to_vec(), child_q[half..].to_vec()]
            } else {
                [
                    child_p[..half].to_vec(),
                    child_p[half..].to_vec(),
                    child_q[..half].to_vec(),
                    child_q[half..].to_vec(),
                ]
            };
            layer_sumcheck(transcript, &point, &lambda, claim, tables, unit, cfg)?
        };
        absorb_field_elements(transcript, &children, cfg);
        let c: F = squeeze_field(transcript, cfg)?;
        let [pl, pr, ql, qr] = children;
        claim_p = cfg.add(&pl, &cfg.mul(&c, &cfg.sub(&pr, &pl)));
        claim_q = cfg.add(&ql, &cfg.mul(&c, &cfg.sub(&qr, &ql)));
        point = s;
        point.push(c);
        layers.push(GkrLayerProof { sumcheck, children });
    }
    Ok((
        FractionalGkrProof { root, layers },
        LeafClaim {
            point,
            numerator: claim_p,
            denominator: claim_q,
        },
    ))
}

/// Verifies a fractional-sum GKR proof for a tree of `depth` leaf
/// variables, returning the claim it leaves on the leaf MLEs. The caller
/// checks the root and discharges the leaf claim.
pub fn verify_fractional_sum<F: SpartanField>(
    transcript: &mut impl Transcript,
    proof: &FractionalGkrProof<F>,
    depth: usize,
    cfg: &F::Config,
) -> Result<LeafClaim<F>, LookupError> {
    if depth == 0 || proof.layers.len() != depth {
        return Err(LookupError::InvalidShape);
    }
    validate_field_elements(&proof.root, cfg)?;
    absorb_field_elements(transcript, &proof.root, cfg);
    let mut point: Vec<F> = Vec::new();
    let mut claim_p = proof.root[0];
    let mut claim_q = proof.root[1];
    for (k, layer) in proof.layers.iter().enumerate() {
        validate_field_elements(&layer.children, cfg)?;
        let [pl, pr, ql, qr] = layer.children;
        let s = if k == 0 {
            if !layer.sumcheck.round_polynomials.is_empty() {
                return Err(LookupError::InvalidShape);
            }
            let p = cfg.add(&cfg.mul(&pl, &qr), &cfg.mul(&pr, &ql));
            let q = cfg.mul(&ql, &qr);
            if p != claim_p || q != claim_q {
                return Err(LookupError::LayerMismatch { layer: k });
            }
            Vec::new()
        } else {
            let lambda: F = squeeze_field(transcript, cfg)?;
            let claim = cfg.add(&claim_p, &cfg.mul(&lambda, &claim_q));
            let (s, terminal) = layer.sumcheck.verify_with_round_boundary(
                transcript,
                claim,
                k,
                cfg,
                &mut UngrindedRoundBoundary,
            )?;
            let qlqr = cfg.mul(&ql, &qr);
            let inner = cfg.add(
                &cfg.add(&cfg.mul(&pl, &qr), &cfg.mul(&pr, &ql)),
                &cfg.mul(&lambda, &qlqr),
            );
            let expected = cfg.mul(&eq_eval(&point, &s, cfg)?, &inner);
            if expected != terminal {
                return Err(LookupError::LayerMismatch { layer: k });
            }
            s
        };
        absorb_field_elements(transcript, &layer.children, cfg);
        let c: F = squeeze_field(transcript, cfg)?;
        claim_p = cfg.add(&pl, &cfg.mul(&c, &cfg.sub(&pr, &pl)));
        claim_q = cfg.add(&ql, &cfg.mul(&c, &cfg.sub(&qr, &ql)));
        point = s;
        point.push(c);
    }
    Ok(LeafClaim {
        point,
        numerator: claim_p,
        denominator: claim_q,
    })
}

impl From<SumcheckError> for LookupError {
    fn from(value: SumcheckError) -> Self {
        Self::Sumcheck(value)
    }
}
