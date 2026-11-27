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

use field::{FieldOps, RingOps};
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
#[cfg(feature = "parallel")]
const PARALLEL_PAIRS: usize = 1 << 12;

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
        for (lo, hi) in low.iter_mut().zip(high.iter_mut()) {
            *hi = cfg.mul(lo, coordinate);
            *lo = cfg.mul(lo, &one_minus);
        }
    }
    table
}

/// `Σ_x eq(point, x) · values[x]` for a table of `2^point.len()` entries.
pub fn evaluate_mle<F: SpartanField>(values: &[F], point: &[F], cfg: &F::Config) -> F {
    debug_assert_eq!(values.len(), 1usize << point.len());
    // Fold the lowest coordinate first.
    let mut current = values.to_vec();
    for coordinate in point {
        let half = current.len() / 2;
        for j in 0..half {
            let (a, b) = (current[2 * j], current[2 * j + 1]);
            current[j] = cfg.add(&a, &cfg.mul(coordinate, &cfg.sub(&b, &a)));
        }
        current.truncate(half);
    }
    current[0]
}

/// Field constants the cubic interpolation needs.
struct Cubic<F> {
    half: F,
    third: F,
    sixth: F,
}

impl<F: SpartanField> Cubic<F> {
    fn new(cfg: &F::Config) -> Result<Self, LookupError> {
        let invert = |value: u64| -> Result<F, LookupError> {
            let element = F::from_with_cfg(value, cfg);
            let inverse = cfg.inverse_ct(&element);
            if !inverse.validity().declassify() {
                return Err(LookupError::FieldTooSmall);
            }
            Ok(*inverse.value())
        };
        Ok(Self {
            half: invert(2)?,
            third: invert(3)?,
            sixth: invert(6)?,
        })
    }

    /// Coefficients `[c0, c1, c2, c3]` of the cubic through `(t, e_t)`,
    /// `t = 0..3`.
    fn coefficients(&self, e: [F; 4], cfg: &F::Config) -> [F; 4] {
        let d1 = cfg.sub(&e[1], &e[0]);
        let d2 = cfg.add(&cfg.sub(&e[2], &cfg.add(&e[1], &e[1])), &e[0]);
        // d3 = e3 − 3 e2 + 3 e1 − e0
        let three = |v: &F| cfg.add(&cfg.add(v, v), v);
        let d3 = cfg.sub(
            &cfg.add(&cfg.sub(&e[3], &three(&e[2])), &three(&e[1])),
            &e[0],
        );
        let d2_half = cfg.mul(&d2, &self.half);
        let d3_half = cfg.mul(&d3, &self.half);
        let c1 = cfg.add(&cfg.sub(&d1, &d2_half), &cfg.mul(&d3, &self.third));
        let c2 = cfg.sub(&d2_half, &d3_half);
        let c3 = cfg.mul(&d3, &self.sixth);
        [e[0], c1, c2, c3]
    }
}

/// The layers of a fraction tree, leaves last: `layers[k]` has `2^k` nodes.
struct FractionTree<F> {
    numerators: Vec<Vec<F>>,
    denominators: Vec<Vec<F>>,
}

impl<F: SpartanField> FractionTree<F> {
    fn build(numerators: Vec<F>, denominators: Vec<F>, cfg: &F::Config) -> Self {
        let depth = numerators.len().trailing_zeros() as usize;
        let mut nums = vec![Vec::new(); depth + 1];
        let mut dens = vec![Vec::new(); depth + 1];
        nums[depth] = numerators;
        dens[depth] = denominators;
        for k in (0..depth).rev() {
            let half = 1usize << k;
            let (child_p, child_q) = (&nums[k + 1], &dens[k + 1]);
            let combine = |x: usize| -> (F, F) {
                let (pl, pr) = (child_p[x], child_p[x + half]);
                let (ql, qr) = (child_q[x], child_q[x + half]);
                (
                    cfg.add(&cfg.mul(&pl, &qr), &cfg.mul(&pr, &ql)),
                    cfg.mul(&ql, &qr),
                )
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

/// The four round-polynomial evaluations at `t = 0, 2, 3` of one pair (the
/// `t = 1` value follows from the running claim).
#[inline]
#[allow(clippy::too_many_arguments)]
fn pair_terms<F: SpartanField>(
    tables: [&[F]; 5],
    j: usize,
    lambda: &F,
    cfg: &F::Config,
) -> [F; 3] {
    // tables: eq, pl, pr, ql, qr
    let mut at = [[F::zero_with_cfg(cfg); 5]; 3];
    for (slot, table) in tables.iter().enumerate() {
        let a = table[2 * j];
        let b = table[2 * j + 1];
        let diff = cfg.sub(&b, &a);
        let two = cfg.add(&b, &diff);
        at[0][slot] = a;
        at[1][slot] = two;
        at[2][slot] = cfg.add(&two, &diff);
    }
    at.map(|v| {
        let [eq, pl, pr, ql, qr] = v;
        let qlqr = cfg.mul(&ql, &qr);
        let inner = cfg.add(
            &cfg.add(&cfg.mul(&pl, &qr), &cfg.mul(&pr, &ql)),
            &cfg.mul(lambda, &qlqr),
        );
        cfg.mul(&eq, &inner)
    })
}

fn round_evaluations<F: SpartanField>(
    tables: [&[F]; 5],
    lambda: &F,
    cfg: &F::Config,
) -> [F; 3] {
    let pairs = tables[0].len() / 2;
    let zero = F::zero_with_cfg(cfg);
    let add3 = |x: [F; 3], y: [F; 3]| -> [F; 3] {
        [cfg.add(&x[0], &y[0]), cfg.add(&x[1], &y[1]), cfg.add(&x[2], &y[2])]
    };
    #[cfg(feature = "parallel")]
    if pairs >= PARALLEL_PAIRS {
        return (0..pairs)
            .into_par_iter()
            .fold(
                || [zero; 3],
                |acc, j| add3(acc, pair_terms(tables, j, lambda, cfg)),
            )
            .reduce(|| [zero; 3], add3);
    }
    (0..pairs).fold([zero; 3], |acc, j| {
        add3(acc, pair_terms(tables, j, lambda, cfg))
    })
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
    let cubic = Cubic::new(cfg)?;
    let tree = FractionTree::build(numerators, denominators, cfg);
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
            let mut claim = cfg.add(&claim_p, &cfg.mul(&lambda, &claim_q));
            let mut eq = eq_table(&point, cfg);
            let mut pl = child_p[..half].to_vec();
            let mut pr = child_p[half..].to_vec();
            let mut ql = child_q[..half].to_vec();
            let mut qr = child_q[half..].to_vec();
            let mut rounds = Vec::with_capacity(k);
            let mut s = Vec::with_capacity(k);
            for _ in 0..k {
                let [e0, e2, e3] = round_evaluations([&eq, &pl, &pr, &ql, &qr], &lambda, cfg);
                let e1 = cfg.sub(&claim, &e0);
                let coefficients = cubic.coefficients([e0, e1, e2, e3], cfg);
                absorb_field_elements(transcript, &coefficients, cfg);
                let challenge: F = squeeze_field(transcript, cfg)?;
                claim = coefficients
                    .iter()
                    .rev()
                    .fold(F::zero_with_cfg(cfg), |acc, c| {
                        cfg.add(&cfg.mul(&acc, &challenge), c)
                    });
                for table in [&mut eq, &mut pl, &mut pr, &mut ql, &mut qr] {
                    fold_in_place(table, &challenge, cfg);
                }
                rounds.push(coefficients);
                s.push(challenge);
            }
            (
                SumcheckProof {
                    round_polynomials: rounds,
                },
                s,
                [pl[0], pr[0], ql[0], qr[0]],
            )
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
