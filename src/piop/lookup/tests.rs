use field::{Fp, FpCtx, RingOps, Uint, create_prime_field};

use super::{
    gkr::{evaluate_mle, prove_fractional_sum, verify_fractional_sum},
    *,
};
use crate::{piop::spartan::SpartanField, transcript::Blake3Transcript};

type F = Fp<2>;

fn field() -> FpCtx<2> {
    // 2^127 − 1, a Mersenne prime.
    create_prime_field(Uint::<2>::from(u128::MAX >> 1))
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn to_field(values: &[u128], cfg: &FpCtx<2>) -> Vec<F> {
    values.iter().map(|v| F::from_with_cfg(*v, cfg)).collect()
}

fn statement<T: LookupTable>(table: &T, num_columns: usize, column_vars: usize) -> LookupStatement<'_, T> {
    LookupStatement {
        table,
        num_columns,
        column_vars,
        value_bits: table.value_bits(),
        beta_grinding_bits: 0,
    }
}

fn roundtrip<T: LookupTable>(
    statement: &LookupStatement<'_, T>,
    columns: &[Vec<u128>],
    multiplicities: &[u64],
) -> Result<(LookupClaims<F>, LookupClaims<F>), LookupError> {
    let cfg = field();
    let mut prover = Blake3Transcript::new();
    let (proof, prover_claims) =
        prove_logup::<F, T>(&mut prover, statement, columns, multiplicities, &cfg)?;
    let mut verifier = Blake3Transcript::new();
    let verifier_claims = verify_logup::<F, T>(&mut verifier, statement, &proof, &cfg)?;
    Ok((prover_claims, verifier_claims))
}

fn check_claims(claims: &LookupClaims<F>, columns: &[Vec<u128>], multiplicities: &[u64]) {
    let cfg = field();
    for (column, eval) in columns.iter().zip(&claims.column_evaluations) {
        assert_eq!(
            evaluate_mle(&to_field(column, &cfg), &claims.column_point, &cfg),
            *eval
        );
    }
    let mu: Vec<u128> = multiplicities.iter().map(|m| u128::from(*m)).collect();
    assert_eq!(
        evaluate_mle(&to_field(&mu, &cfg), &claims.multiplicity_point, &cfg),
        claims.multiplicity_evaluation
    );
}

#[test]
fn fractional_gkr_roundtrip_matches_the_tree() {
    let cfg = field();
    let mut rng = Rng(7);
    for depth in 1..=7 {
        let len = 1usize << depth;
        let p: Vec<F> = (0..len).map(|_| F::from_with_cfg(rng.next(), &cfg)).collect();
        let q: Vec<F> = (0..len)
            .map(|_| F::from_with_cfg(rng.next() | 1, &cfg))
            .collect();
        let mut prover = Blake3Transcript::new();
        let (proof, leaf) = prove_fractional_sum(&mut prover, p.clone(), q.clone(), &cfg).unwrap();
        // The root is the fraction sum.
        let (num, den) = p.iter().zip(&q).fold((cfg.zero(), cfg.one()), |(n, d), (pi, qi)| {
            (cfg.add(&cfg.mul(&n, qi), &cfg.mul(pi, &d)), cfg.mul(&d, qi))
        });
        assert_eq!(cfg.mul(&proof.root[0], &den), cfg.mul(&num, &proof.root[1]));
        // The leaf claim is the leaf MLEs at the leaf point.
        assert_eq!(evaluate_mle(&p, &leaf.point, &cfg), leaf.numerator);
        assert_eq!(evaluate_mle(&q, &leaf.point, &cfg), leaf.denominator);
        let mut verifier = Blake3Transcript::new();
        let verified = verify_fractional_sum(&mut verifier, &proof, depth, &cfg).unwrap();
        assert_eq!(verified, leaf);
    }
}

#[test]
fn fractional_gkr_rejects_tampering() {
    let cfg = field();
    let mut rng = Rng(11);
    let depth = 5;
    let len = 1usize << depth;
    let p: Vec<F> = (0..len).map(|_| F::from_with_cfg(rng.next(), &cfg)).collect();
    let q: Vec<F> = (0..len)
        .map(|_| F::from_with_cfg(rng.next() | 1, &cfg))
        .collect();
    let mut prover = Blake3Transcript::new();
    let (proof, _) = prove_fractional_sum(&mut prover, p, q, &cfg).unwrap();
    let bump = |x: &F| cfg.add(x, &cfg.one());

    let mut root = proof.clone();
    root.root[0] = bump(&root.root[0]);
    assert!(verify_fractional_sum(&mut Blake3Transcript::new(), &root, depth, &cfg).is_err());

    for layer in 0..depth {
        for child in 0..4 {
            let mut bad = proof.clone();
            bad.layers[layer].children[child] = bump(&bad.layers[layer].children[child]);
            assert!(
                verify_fractional_sum(&mut Blake3Transcript::new(), &bad, depth, &cfg).is_err(),
                "layer {layer} child {child}"
            );
        }
    }
    let mut bad = proof.clone();
    bad.layers[3].sumcheck.round_polynomials[1][2] =
        bump(&bad.layers[3].sumcheck.round_polynomials[1][2]);
    assert!(verify_fractional_sum(&mut Blake3Transcript::new(), &bad, depth, &cfg).is_err());
    assert!(verify_fractional_sum(&mut Blake3Transcript::new(), &proof, depth + 1, &cfg).is_err());
}

#[test]
fn range_lookup_roundtrips_and_leaves_correct_claims() {
    let table = RangeTable { bits: 8 };
    let mut rng = Rng(3);
    for (num_columns, column_vars) in [(1, 1), (1, 6), (3, 5), (4, 4), (5, 3)] {
        let columns: Vec<Vec<u128>> = (0..num_columns)
            .map(|_| (0..1 << column_vars).map(|_| u128::from(rng.below(256))).collect())
            .collect();
        let mu = multiplicities(&table, &columns).unwrap();
        let st = statement(&table, num_columns, column_vars);
        let (prover, verifier) = roundtrip(&st, &columns, &mu).unwrap();
        assert_eq!(prover, verifier);
        check_claims(&verifier, &columns, &mu);
    }
}

#[test]
fn xor_lookup_roundtrips() {
    let table = XorTable { bits: 4 };
    let mut rng = Rng(5);
    let columns: Vec<Vec<u128>> = (0..2)
        .map(|_| {
            (0..1 << 7)
                .map(|_| table.encode(u128::from(rng.below(16)), u128::from(rng.below(16))))
                .collect()
        })
        .collect();
    let mu = multiplicities(&table, &columns).unwrap();
    let st = statement(&table, 2, 7);
    let (_, claims) = roundtrip(&st, &columns, &mu).unwrap();
    check_claims(&claims, &columns, &mu);

    // The closed-form MLE agrees with the dense one.
    let cfg = field();
    let dense: Vec<u128> = (0..1 << table.log_len()).map(|i| table.value(i)).collect();
    let point: Vec<F> = (0..table.log_len())
        .map(|_| F::from_with_cfg(rng.next(), &cfg))
        .collect();
    assert_eq!(
        table.evaluate_mle(&point, &cfg),
        evaluate_mle(&to_field(&dense, &cfg), &point, &cfg)
    );
}

#[test]
fn explicit_table_with_repeats_roundtrips() {
    let table = ExplicitTable::new(vec![5, 9, 9, 1 << 40, 3, 5, 77, 0]).unwrap();
    let mut rng = Rng(9);
    let entries = [5u128, 9, 1 << 40, 3, 77, 0];
    let columns: Vec<Vec<u128>> = (0..3)
        .map(|_| (0..1 << 4).map(|_| entries[rng.below(6) as usize]).collect())
        .collect();
    let mu = multiplicities(&table, &columns).unwrap();
    let st = statement(&table, 3, 4);
    let (_, claims) = roundtrip(&st, &columns, &mu).unwrap();
    check_claims(&claims, &columns, &mu);
}

#[test]
fn off_table_values_are_rejected_even_with_even_counts() {
    let table = RangeTable { bits: 8 };
    let mut rng = Rng(13);
    let honest: Vec<Vec<u128>> = (0..2)
        .map(|_| (0..1 << 5).map(|_| u128::from(rng.below(256))).collect())
        .collect();
    let honest_mu = multiplicities(&table, &honest).unwrap();
    assert!(matches!(
        multiplicities(&table, &[vec![256; 32]]),
        Err(LookupError::ValueNotInTable { column: 0, row: 0 })
    ));

    // One value out of range, then the same value twice (an even count that
    // would cancel in characteristic two), each time with the honest
    // multiplicities or with the count moved onto a table entry.
    for positions in [vec![(0, 3)], vec![(0, 3), (1, 17)]] {
        let mut cheat = honest.clone();
        let mut moved = honest_mu.clone();
        for &(column, row) in &positions {
            let old = cheat[column][row] as usize;
            cheat[column][row] = 256 + 4; // 4 mod 256, but not in the table
            moved[old] -= 1;
            moved[4] += 1;
        }
        let st = statement(&table, 2, 5);
        assert!(roundtrip(&st, &cheat, &honest_mu).is_err());
        assert!(roundtrip(&st, &cheat, &moved).is_err());
    }
}

#[test]
fn wrong_multiplicities_are_rejected() {
    let table = RangeTable { bits: 6 };
    let mut rng = Rng(17);
    let columns: Vec<Vec<u128>> = vec![(0..1 << 6).map(|_| u128::from(rng.below(64))).collect()];
    let mut mu = multiplicities(&table, &columns).unwrap();
    let from = mu.iter().position(|m| *m > 0).unwrap();
    mu[from] -= 1;
    mu[(from + 1) % 64] += 1;
    let st = statement(&table, 1, 6);
    assert_eq!(roundtrip(&st, &columns, &mu).unwrap_err(), LookupError::RootMismatch);
}

#[test]
fn tampered_column_evaluations_are_rejected() {
    let table = RangeTable { bits: 4 };
    let cfg = field();
    let columns = vec![(0..8).map(|i| i as u128).collect::<Vec<_>>(); 2];
    let mu = multiplicities(&table, &columns).unwrap();
    let st = statement(&table, 2, 3);
    let (mut proof, _) =
        prove_logup::<F, _>(&mut Blake3Transcript::new(), &st, &columns, &mu, &cfg).unwrap();
    proof.column_evaluations[1] = cfg.add(&proof.column_evaluations[1], &cfg.one());
    assert_eq!(
        verify_logup::<F, _>(&mut Blake3Transcript::new(), &st, &proof, &cfg).unwrap_err(),
        LookupError::LeafMismatch
    );
}

#[test]
fn beta_grinding_roundtrips_and_is_checked() {
    let table = RangeTable { bits: 4 };
    let cfg = field();
    let columns = vec![(0..16).map(|i| (i % 16) as u128).collect::<Vec<_>>()];
    let mu = multiplicities(&table, &columns).unwrap();
    let mut st = statement(&table, 1, 4);
    st.beta_grinding_bits = 8;
    let (mut proof, _) =
        prove_logup::<F, _>(&mut Blake3Transcript::new(), &st, &columns, &mu, &cfg).unwrap();
    verify_logup::<F, _>(&mut Blake3Transcript::new(), &st, &proof, &cfg).unwrap();
    proof.beta_nonce ^= 1;
    assert!(verify_logup::<F, _>(&mut Blake3Transcript::new(), &st, &proof, &cfg).is_err());
}

#[test]
fn grinding_bits_cover_the_beta_term() {
    // (2^24 + 2^16) lookups+table against a 100-bit prime (q ≥ 2^99):
    // ⌈log₂(2^24 + 2^16)⌉ = 25, so 100 + 25 − 99 = 26 bits.
    assert_eq!(beta_grinding_bits(100, 1 << 24, 1 << 16, 100), 26);
    // A full-width 128-bit prime covers it.
    assert_eq!(beta_grinding_bits(100, 1 << 24, 1 << 16, 128), 0);
}

#[test]
fn values_wider_than_the_prime_are_rejected() {
    let table = RangeTable { bits: 4 };
    let mut st = statement(&table, 1, 4);
    st.value_bits = 127;
    let columns = vec![vec![0u128; 16]];
    let mu = multiplicities(&table, &columns).unwrap();
    assert!(matches!(
        roundtrip(&st, &columns, &mu),
        Err(LookupError::ValuesTooWide { .. })
    ));
}

#[test]
fn optimized_gkr_prover_matches_the_reference_byte_for_byte() {
    let cfg = field();
    let mut rng = Rng(11);
    for depth in 1..=14 {
        let len = 1usize << depth;
        for unit in [false, true] {
            let p: Vec<F> = (0..len)
                .map(|_| {
                    if unit {
                        cfg.one()
                    } else {
                        F::from_with_cfg(rng.below(1 << 20), &cfg)
                    }
                })
                .collect();
            let q: Vec<F> = (0..len)
                .map(|_| F::from_with_cfg(u128::from(rng.next()) << 40 | 1, &cfg))
                .collect();
            let mut fast = Blake3Transcript::new();
            let mut slow = Blake3Transcript::new();
            let new = prove_fractional_sum(&mut fast, p.clone(), q.clone(), &cfg).unwrap();
            let old = reference::prove_fractional_sum(&mut slow, p, q, &cfg).unwrap();
            assert_eq!(new, old, "depth {depth}, unit numerators {unit}");
            let next = |t: &mut Blake3Transcript| -> u128 {
                crate::transcript::traits::Transcript::get_challenge(t)
            };
            assert_eq!(next(&mut fast), next(&mut slow));
        }
    }
}

#[test]
fn layer_sumcheck_handles_a_zero_coordinate() {
    // ρ_j = 0 leaves no way to derive g_j(1) from the claim; the prover sums
    // it directly. The proof must still verify and match the reference.
    use crate::sumcheck::{UngrindedRoundBoundary, proof::eq_eval};
    let cfg = field();
    let mut rng = Rng(5);
    let k = 6;
    let half = 1usize << k;
    for unit in [false, true] {
        let mut rho: Vec<F> = (0..k).map(|_| F::from_with_cfg(rng.next(), &cfg)).collect();
        rho[2] = cfg.zero();
        let lambda = F::from_with_cfg(rng.next(), &cfg);
        let tables: [Vec<F>; 4] = std::array::from_fn(|slot| {
            (0..half)
                .map(|_| {
                    if unit && slot < 2 {
                        cfg.one()
                    } else {
                        F::from_with_cfg(rng.next(), &cfg)
                    }
                })
                .collect()
        });
        let h = |pl: &F, pr: &F, ql: &F, qr: &F| {
            cfg.add(
                &cfg.add(&cfg.mul(pl, qr), &cfg.mul(pr, ql)),
                &cfg.mul(&lambda, &cfg.mul(ql, qr)),
            )
        };
        let eq = super::gkr::eq_table(&rho, &cfg);
        let claim = (0..half).fold(cfg.zero(), |acc, x| {
            cfg.add(
                &acc,
                &cfg.mul(&eq[x], &h(&tables[0][x], &tables[1][x], &tables[2][x], &tables[3][x])),
            )
        });
        let inputs = if unit {
            [Vec::new(), Vec::new(), tables[2].clone(), tables[3].clone()]
        } else {
            tables.clone()
        };
        let (proof, s, children) = super::gkr::layer_sumcheck(
            &mut Blake3Transcript::new(),
            &rho,
            &lambda,
            claim,
            inputs,
            unit,
            &cfg,
        )
        .unwrap();
        let (point, terminal) = proof
            .verify_with_round_boundary(
                &mut Blake3Transcript::new(),
                claim,
                k,
                &cfg,
                &mut UngrindedRoundBoundary,
            )
            .unwrap();
        assert_eq!(point, s);
        let [pl, pr, ql, qr] = children;
        for (slot, value) in children.iter().enumerate() {
            assert_eq!(*value, evaluate_mle(&tables[slot], &s, &cfg));
        }
        assert_eq!(
            terminal,
            cfg.mul(&eq_eval(&rho, &s, &cfg).unwrap(), &h(&pl, &pr, &ql, &qr))
        );
    }
}

/// The first, straightforward prover (every round evaluates the cubic at
/// four points over five folded tables). The optimized prover must produce
/// byte-identical proofs.
mod reference {
    use field::{FieldOps, RingOps};
    #[cfg(feature = "parallel")]
    use rayon::prelude::*;

    use crate::{
        piop::{
            lookup::{
                LookupError,
                gkr::{FractionalGkrProof, GkrLayerProof, LeafClaim, eq_table},
            },
            spartan::{SpartanField, absorb_field_elements, squeeze_field},
        },
        sumcheck::SumcheckProof,
        transcript::traits::Transcript,
    };

    #[cfg(feature = "parallel")]
    const PARALLEL_PAIRS: usize = 1 << 12;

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
    pub(super) fn prove_fractional_sum<F: SpartanField>(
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
}
