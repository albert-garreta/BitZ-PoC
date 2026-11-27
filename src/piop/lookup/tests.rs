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
