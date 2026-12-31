use super::*;
use crate::piop::spartan::SpartanField as _;
use crate::piop::spartan::raw_monty::RawFieldStorage;
use circuit::linear_map::binary::VirtualMap;
use field::Uint;
use num_bigint::{BigInt, BigUint};
use sha2::{Digest, Sha256};

fn word(value: &BigUint) -> [u8; 32] {
    let bytes = value.to_bytes_be();
    let mut out = [0; 32];
    out[32 - bytes.len()..].copy_from_slice(&bytes);
    out
}

pub(super) fn fixture() -> (Sha256EcdsaStatement, Vec<u8>) {
    fixture_at(3)
}

/// The same test-only signature (d=1, k=1) over a `64·(2^exponent − 1)`-byte message.
pub(super) fn fixture_at(exponent: u8) -> (Sha256EcdsaStatement, Vec<u8>) {
    let hex = |s: &[u8]| BigUint::parse_bytes(s, 16).unwrap();
    let gx = hex(b"6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");
    let gy = hex(b"4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5");
    let n = hex(b"ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
    let message: Vec<_> = (0..64 * ((1usize << exponent) - 1))
        .map(|i| i as u8)
        .collect();
    let digest = BigUint::from_bytes_be(&Sha256::digest(&message));
    if exponent == 3 {
        // Independently computed SHA-256 of bytes[i] = i mod 256, length 448.
        assert_eq!(
            digest,
            hex(b"afcdb4646801a7f0c78048754ff01adec0da00eb73b20dc0dde7f089c2c24640")
        );
    }
    // Test-only ECDSA key d=1 and nonce k=1: Q=G, r=G.x, s=z+r mod n.
    let s = (&digest + &gx) % n;
    (
        Sha256EcdsaStatement {
            log_compressions: exponent,
            qx: word(&gx),
            qy: word(&gy),
            r: word(&gx),
            s: word(&s),
        },
        message,
    )
}

/// A third-party secp256k1 signature (RustCrypto `k256`) over the same
/// message shape. The key is fixed but not a small multiple of the generator:
/// the matched circuit, like Binius64's, asserts the doubling case away, and
/// `Q = G` would collide inside the Strauss ladder.
pub(super) fn secp256k1_fixture_at(exponent: u8) -> (Sha256EcdsaStatement, Vec<u8>) {
    use k256::ecdsa::{Signature, SigningKey, signature::Signer};
    let message: Vec<_> = (0..64 * ((1usize << exponent) - 1))
        .map(|i| (i * 7 + 3) as u8)
        .collect();
    let key = SigningKey::from_bytes((&[23u8; 32]).into()).unwrap();
    let signature: Signature = key.sign(&message);
    let point = key.verifying_key().to_encoded_point(false);
    let (r, s) = signature.split_bytes();
    (
        Sha256EcdsaStatement {
            log_compressions: exponent,
            qx: (*point.x().unwrap()).into(),
            qy: (*point.y().unwrap()).into(),
            r: r.into(),
            s: s.into(),
        },
        message,
    )
}

#[test]
fn compact_map_matches_generated_witness_and_exact_constraints() {
    // Cover bit packing, tiles within columns, and tiles spanning columns.
    for exponent in [3, 6, 10] {
        let (statement, message) = fixture_at(exponent);
        map_matches_witness(EcdsaCircuit::P256Paper, statement, &message);
    }
    for exponent in [3, 6] {
        let (statement, message) = secp256k1_fixture_at(exponent);
        map_matches_witness(EcdsaCircuit::Secp256k1BiniusMatched, statement, &message);
    }
}

fn map_matches_witness(circuit: EcdsaCircuit, statement: Sha256EcdsaStatement, message: &[u8]) {
    let exponent = statement.log_compressions;
    let prepared =
        prepare_sha256_ecdsa_on(circuit, exponent as usize, 100, OuterMode::Split).unwrap();
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, message).unwrap();
    assert_eq!(prepared.local.rows(), circuit.r1cs_rows());
    assert_eq!(prepared.circuit(), circuit);
    let mut mapped = vec![false; prepared.map.rows()];
    let mut nnz = 0;
    for c in 0..prepared.live_source_bits() {
        let row = c & (prepared.f_layout.rows() - 1);
        let bit = witness.f_rows[c >> prepared.f_layout.row_vars][row / 64] >> (row % 64) & 1 != 0;
        for r in prepared.map.column_rows(c).unwrap() {
            mapped[r] ^= bit;
            nnz += 1;
        }
    }
    assert_eq!(nnz, prepared.map.nnz());
    for (i, bit) in mapped.into_iter().enumerate() {
        assert_eq!(
            bit,
            witness.h_bit(i, &prepared.h_layout) != 0,
            "{circuit:?} virtual bit {i}"
        );
    }
    let integer = |v: &[u64]| {
        BigInt::from_signed_bytes_le(&v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>())
    };
    for (i, ((a, b), c)) in witness
        .products
        .a_mw
        .iter()
        .zip(witness.products.b_mw.iter())
        .zip(witness.products.c_mw.iter())
        .enumerate()
    {
        assert_eq!(integer(a) * integer(b), integer(c), "{circuit:?} row {i}");
    }
    for bit in 0..1024 {
        assert_eq!(
            witness.h_bit(
                prepared.map.h_offset + prepared.local.public_h[bit],
                &prepared.h_layout
            ) != 0,
            statement.bit(bit)
        );
    }
}

#[test]
fn outer_integer_rows_match_independent_field_products() {
    use crate::piop::spartan::u32_mul_relation::SpartanBitzField as F;

    // Any prime above 2^64 exercises the native reduction; the sampled
    // 113-bit primes are covered by the pinned transcript.
    let modulus: u128 = (1u128 << 127) - 1;
    let cfg = F::make_cfg(&Uint::from(modulus)).unwrap();
    use crate::sumcheck::outer::OuterRows;
    use field::IntegerEmbedding;
    let (statement, message) = fixture();
    for mode in [OuterMode::Split, OuterMode::AllRows] {
        let prepared = prepare_sha256_ecdsa(3, 100, mode).unwrap();
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let field = witness.build_outer_product_mles(&prepared, modulus, &cfg);
        let rows = witness.outer_integer_rows(&prepared);
        assert_eq!(
            rows.dimensions(),
            (
                field.az.evaluations.len(),
                field.bz.evaluations.len(),
                field.cz.evaluations.len()
            )
        );
        for i in 0..field.az.evaluations.len() {
            assert_eq!(
                cfg.from_integer(&rows.a(i)),
                field.az.evaluations[i],
                "{mode:?} A row {i}"
            );
            assert_eq!(
                cfg.from_integer(&rows.b(i)),
                field.bz.evaluations[i],
                "{mode:?} B row {i}"
            );
            assert_eq!(
                cfg.from_integer(&rows.c(i)),
                field.cz.evaluations[i],
                "{mode:?} C row {i}"
            );
        }
    }
}

#[test]
fn transposed_assignment_rows_prove_and_verify() {
    use crate::transcript::Blake3Transcript;
    let prepared = prepare_sha256_ecdsa(6, 100, OuterMode::Split).unwrap();
    let (statement, message) = fixture_at(6);
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let proof = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    )
    .unwrap();
    verify_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &hint.commitment,
        &proof,
    )
    .unwrap();
}

#[test]
fn rejects_wrong_message_length_and_zero_scalar() {
    let prepared = prepare_sha256_ecdsa(3, 100, OuterMode::Split).unwrap();
    let (mut statement, message) = fixture();
    assert!(generate_sha256_ecdsa_witness(&prepared, &statement, &message[..447]).is_err());
    statement.r = [0; 32];
    assert!(generate_sha256_ecdsa_witness(&prepared, &statement, &message).is_err());
}

#[test]
fn rejects_invalid_signature_even_with_matching_statement_and_commitment() {
    use crate::transcript::Blake3Transcript;
    let prepared = prepare_sha256_ecdsa(3, 100, OuterMode::Split).unwrap();
    let (mut statement, message) = fixture();
    statement.s[31] ^= 1;
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let result = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    );
    if let Ok(proof) = result {
        assert!(
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                &prepared,
                &statement,
                &hint.commitment,
                &proof,
            )
            .is_err()
        );
    }
}

#[test]
fn split_and_all_rows_prove_verify_and_reject_tampering() {
    use crate::transcript::Blake3Transcript;
    use crate::transcript::traits::Transcript;
    let (statement, message) = fixture();
    for selection in [
        crate::ligerito_flock::LigeritoSelection::JOHNSON,
        crate::ligerito_flock::LigeritoSelection::MATCHED_UDR,
    ] {
        for mode in [OuterMode::Split, OuterMode::AllRows] {
            let prepared = prepare_sha256_ecdsa(3, 100, mode)
                .unwrap()
                .with_ligerito(selection)
                .unwrap();
            let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
            let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
            let mut prover_transcript = Blake3Transcript::new();
            let mut verifier_transcript = Blake3Transcript::new();
            let proof = prove_sha256_ecdsa(
                &mut prover_transcript,
                &prepared,
                &statement,
                &witness,
                &hint,
                4,
            )
            .unwrap();
            let bytes = proof.to_bytes();
            let proof = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
            assert_eq!(proof.to_bytes(), bytes);
            assert!(Sha256EcdsaProof::from_bytes(&bytes[..bytes.len() - 1]).is_err());
            let mut appended = bytes.clone();
            appended.push(0);
            assert!(Sha256EcdsaProof::from_bytes(&appended).is_err());
            verify_sha256_ecdsa(
                &mut verifier_transcript,
                &prepared,
                &statement,
                &hint.commitment,
                &proof,
            )
            .unwrap();
            assert_eq!(
                prover_transcript.get_challenge::<u128>(),
                verifier_transcript.get_challenge::<u128>()
            );
            let foreign_selection =
                if selection == crate::ligerito_flock::LigeritoSelection::JOHNSON {
                    crate::ligerito_flock::LigeritoSelection::MATCHED_UDR
                } else {
                    crate::ligerito_flock::LigeritoSelection::JOHNSON
                };
            let foreign = prepare_sha256_ecdsa(3, 100, mode)
                .unwrap()
                .with_ligerito(foreign_selection)
                .unwrap();
            assert!(
                verify_sha256_ecdsa(
                    &mut Blake3Transcript::new(),
                    &foreign,
                    &statement,
                    &hint.commitment,
                    &proof
                )
                .is_err()
            );
            let mut changed = statement.clone();
            changed.s[31] ^= 1;
            assert!(
                verify_sha256_ecdsa(
                    &mut Blake3Transcript::new(),
                    &prepared,
                    &changed,
                    &hint.commitment,
                    &proof
                )
                .is_err()
            );
            let other = prepare_sha256_ecdsa(
                3,
                100,
                if mode == OuterMode::Split {
                    OuterMode::AllRows
                } else {
                    OuterMode::Split
                },
            )
            .unwrap();
            assert!(
                verify_sha256_ecdsa(
                    &mut Blake3Transcript::new(),
                    &other,
                    &statement,
                    &hint.commitment,
                    &proof
                )
                .is_err()
            );
        }
    }
}

#[test]
fn secp256k1_matched_proves_verifies_and_is_bound_to_its_circuit() {
    use crate::transcript::Blake3Transcript;
    let circuit = EcdsaCircuit::Secp256k1BiniusMatched;
    let (statement, message) = secp256k1_fixture_at(3);
    let prepared = prepare_sha256_ecdsa_on(circuit, 3, 100, OuterMode::Split).unwrap();
    assert_eq!(prepared.circuit(), circuit);
    assert_eq!(
        prepared.nonlinear_rows() + prepared.local.linear.len(),
        circuit.r1cs_rows()
    );
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let proof = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    )
    .unwrap();
    let bytes = proof.to_bytes();
    let proof = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
    verify_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &hint.commitment,
        &proof,
    )
    .unwrap();
    for field in ["qx", "r", "s", "exponent"] {
        let mut changed = statement.clone();
        match field {
            "qx" => changed.qx[31] ^= 1,
            "r" => changed.r[31] ^= 1,
            "s" => changed.s[31] ^= 1,
            _ => changed.log_compressions += 1,
        }
        assert!(
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                &prepared,
                &changed,
                &hint.commitment,
                &proof
            )
            .is_err(),
            "accepted changed {field}"
        );
    }
    // The relation digest differs per circuit: the paper's P-256 verifier
    // rejects the secp256k1 proof, and its own fixture is not a secp256k1
    // instance (the key is not on that curve, so witness generation fails
    // or the proof is rejected).
    let paper = prepare_sha256_ecdsa(3, 100, OuterMode::Split).unwrap();
    assert!(
        verify_sha256_ecdsa(
            &mut Blake3Transcript::new(),
            &paper,
            &statement,
            &hint.commitment,
            &proof
        )
        .is_err()
    );
    let (p256_statement, p256_message) = fixture();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let witness = generate_sha256_ecdsa_witness(&prepared, &p256_statement, &p256_message)?;
        let hint = commit_sha256_ecdsa(&prepared, &witness)?;
        let proof = prove_sha256_ecdsa(
            &mut Blake3Transcript::new(),
            &prepared,
            &p256_statement,
            &witness,
            &hint,
            4,
        )?;
        verify_sha256_ecdsa(
            &mut Blake3Transcript::new(),
            &prepared,
            &p256_statement,
            &hint.commitment,
            &proof,
        )
    }));
    assert!(
        !matches!(outcome, Ok(Ok(()))),
        "the matched circuit accepted a P-256 instance"
    );
}

#[test]
fn security_profiles_cover_both_targets_for_all_shapes() {
    for circuit in EcdsaCircuit::ALL {
        for exponent in 3..=16 {
            for target in [100, 128] {
                for mode in [OuterMode::Split, OuterMode::AllRows] {
                    let prepared =
                        prepare_sha256_ecdsa_on(circuit, exponent, target, mode).unwrap();
                    let security = prepared.security().unwrap();
                    assert!(security.compute_economic_security_bits() >= f64::from(target));
                    assert!(
                        security.compute_statistical_security_bits()
                            < security.compute_economic_security_bits()
                    );
                    assert!(security.blocks.iter().all(|b| b.grinding_bits <= 32));
                }
            }
        }
    }
}

#[test]
fn security_profiles_cover_both_targets_for_all_shapes_legacy_entry_point() {
    for exponent in [3, 16] {
        for target in [100, 128] {
            for mode in [OuterMode::Split, OuterMode::AllRows] {
                let prepared = prepare_sha256_ecdsa(exponent, target, mode).unwrap();
                let security = prepared.security().unwrap();
                assert!(security.compute_economic_security_bits() >= f64::from(target));
                assert!(
                    security.compute_statistical_security_bits()
                        < security.compute_economic_security_bits()
                );
                assert!(security.blocks.iter().all(|b| b.grinding_bits <= 32));
            }
        }
    }
}

#[test]
fn beep_schedule_binds_one_deep_batch_per_commitment() {
    use crate::ligerito_flock::LigeritoSelection;
    for target in [100, 128] {
        for selection in [LigeritoSelection::BEEP, LigeritoSelection::BEEP_PRS] {
            let prepared = prepare_sha256_ecdsa(5, target, OuterMode::Split)
                .unwrap()
                .with_ligerito(selection)
                .unwrap();
            let config = prepared.ligerito_configuration();
            let security = prepared.security().unwrap();
            assert!(security.compute_economic_security_bits() >= f64::from(target) - 1e-9);
            assert_eq!(security.ood.unwrap().deep, config.deep_round());
            assert!(!security.blocks.iter().any(|b| b.label == "bitz/ood-batch"));

            // Level zero is sampled in Round 0. The next batch precedes
            // queries to the previous level, and beta has its own block.
            let mut blocks = security.flock.blocks.iter();
            let levels = &config.security().levels;
            for (i, level) in levels.iter().enumerate() {
                let (fold, query) = level.paper_predicted_bits();
                for j in 0..level.k_recursive {
                    let block = blocks.next().unwrap();
                    assert_eq!(block.label, format!("fold/{i}/{j}"));
                    assert_eq!(
                        block.native_bits.unwrap_or(0) as usize,
                        level.fold_grinding_bits
                    );
                    assert_eq!(block.raw_error, 2f64.powf(-fold) + 2f64.powi(-127));
                }
                if let Some(next) = levels.get(i + 1) {
                    let block = blocks.next().unwrap();
                    assert_eq!(block.label, format!("deep/{}", i + 1));
                    assert_eq!(
                        block.raw_error,
                        2f64.powf(-next.paper_predicted_ood_bits().unwrap())
                    );
                }
                let block = blocks.next().unwrap();
                assert_eq!(block.label, format!("queries/{i}"));
                assert_eq!(block.raw_error, 2f64.powf(-query));
                if i + 1 < levels.len() {
                    assert_eq!(blocks.next().unwrap().label, format!("introduce/{i}"));
                }
            }
            assert!(blocks.next().is_none());
        }
    }
}

#[test]
fn beep_prs_sha256_ecdsa_roundtrip_and_profile_binding() {
    use crate::{ligerito_flock::LigeritoSelection, transcript::Blake3Transcript};
    let (statement, message) = fixture();
    for target in [100, 128] {
        let prepare = |name| {
            prepare_sha256_ecdsa(3, target, OuterMode::Split)
                .unwrap()
                .with_ligerito(LigeritoSelection::parse(name, target as usize).unwrap())
                .unwrap()
        };
        let prs = prepare("beep-prs:3:3");
        let rs = prepare("beep:3:3");
        let witness = generate_sha256_ecdsa_witness(&prs, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prs, &witness).unwrap();
        let prove = |prepared| {
            prove_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                prepared,
                &statement,
                &witness,
                &hint,
                4,
            )
        };
        let verify = |prepared: &PreparedSha256Ecdsa, proof: &Sha256EcdsaProof| {
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                prepared,
                &statement,
                &hint.commitment,
                proof,
            )
        };
        let bytes = prove(&prs).unwrap().to_bytes();
        let mut decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.to_bytes(), bytes);
        verify(&prs, &decoded).unwrap();
        assert!(prove(&rs).is_err());
        assert!(verify(&rs, &decoded).is_err());
        let round = decoded.opening.ood.as_mut().unwrap();
        let shape = prs.ligerito_configuration().deep_round().unwrap();
        assert_eq!(round.deep.len(), shape.answered as usize);
        round.deep[0] += field::Gf128::ONE;
        assert!(verify(&prs, &decoded).is_err());
    }
}

#[test]
fn strengthened_128_profile_proves_and_rejects_extra_nonce() {
    use crate::transcript::Blake3Transcript;
    let (statement, message) = fixture();
    let prepared = prepare_sha256_ecdsa(3, 128, OuterMode::Split).unwrap();
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let proof = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    )
    .unwrap();
    let mut proof = Sha256EcdsaProof::from_bytes(&proof.to_bytes()).unwrap();
    verify_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &hint.commitment,
        &proof,
    )
    .unwrap();
    proof.opening.transcript.narg_string.push(0);
    assert!(
        verify_sha256_ecdsa(
            &mut Blake3Transcript::new(),
            &prepared,
            &statement,
            &hint.commitment,
            &proof
        )
        .is_err()
    );
}

#[test]
fn rejects_a_valid_sha_trace_joined_to_an_unrelated_valid_signature_trace() {
    use crate::{pcs::IntegerMatrixLayout, transcript::Blake3Transcript};
    let prepared = prepare_sha256_ecdsa(3, 100, OuterMode::Split).unwrap();
    let (statement, mut message) = fixture();
    let mut witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    message[0] ^= 1;
    let different = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let copy_prefix =
        |dst: &mut [Vec<u64>], src: &[Vec<u64>], params: &IntegerMatrixLayout, len: usize| {
            for i in 0..len {
                let row = i & (params.rows() - 1);
                let column = i >> params.row_vars;
                let mask = 1u64 << (row % 64);
                dst[column][row / 64] =
                    (dst[column][row / 64] & !mask) | (src[column][row / 64] & mask);
            }
        };
    // Both traces separately satisfy their rows. Only the virtual-map digest
    // alias connects the changed SHA trace to the original P-256 trace.
    copy_prefix(
        std::sync::Arc::make_mut(&mut witness.f_rows).as_mut_slice(),
        &different.f_rows,
        &prepared.f_layout,
        prepared.map.f_offset,
    );
    copy_prefix(
        &mut witness.h_rows,
        &different.h_rows,
        &prepared.h_layout,
        prepared.map.h_offset,
    );
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let result = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    );
    if let Ok(proof) = result {
        assert!(
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                &prepared,
                &statement,
                &hint.commitment,
                &proof
            )
            .is_err()
        );
    }
}

/// Both outer modes round-trip with early OOD and reject retired codecs.
#[test]
fn bitz_opening_roundtrips_and_rejects_old_versions() {
    use crate::transcript::Blake3Transcript;
    use crate::transcript::traits::Transcript;
    let (statement, message) = fixture();
    for mode in [OuterMode::Split, OuterMode::AllRows] {
        let prepared = prepare_sha256_ecdsa(3, 100, mode)
            .unwrap()
            .with_ligerito(crate::ligerito_flock::LigeritoSelection::JOHNSON)
            .unwrap();
        assert!(
            prepared.bitz.is_some(),
            "the chained map should get the structured bitz opening"
        );
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
        let mut prover_transcript = Blake3Transcript::new();
        let mut verifier_transcript = Blake3Transcript::new();
        let proof = prove_sha256_ecdsa(
            &mut prover_transcript,
            &prepared,
            &statement,
            &witness,
            &hint,
            4,
        )
        .unwrap();
        let bytes = proof.to_bytes();
        assert_eq!(&bytes[..8], b"BITZSW02");
        let proof = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
        assert_eq!(proof.to_bytes(), bytes);
        verify_sha256_ecdsa(
            &mut verifier_transcript,
            &prepared,
            &statement,
            &hint.commitment,
            &proof,
        )
        .unwrap();
        assert_eq!(
            prover_transcript.get_challenge::<u128>(),
            verifier_transcript.get_challenge::<u128>()
        );
        // Extra opening bytes are refused.
        let mut padded = proof.clone();
        padded.opening.transcript.narg_string.push(0);
        let padded = Sha256EcdsaProof::from_bytes(&padded.to_bytes()).unwrap();
        assert!(
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                &prepared,
                &statement,
                &hint.commitment,
                &padded
            )
            .is_err()
        );
        for magic in [b"BITZSE03", b"BITZSW01"] {
            let mut old = bytes.clone();
            old[..8].copy_from_slice(magic);
            assert!(Sha256EcdsaProof::from_bytes(&old).is_err());
        }
    }
}

/// The structured bitz opening is the default up to 2^7 compressions; from
/// 2^8 on the relation keeps the dense virtual opening unless asked for the
/// structured one, which every size admits.
#[test]
fn bitz_structured_opening_is_the_default_up_to_128_compressions() {
    for (log_compressions, structured) in [(3, true), (7, true), (8, false), (9, false)] {
        let prepared = prepare_sha256_ecdsa(log_compressions, 100, OuterMode::Split).unwrap();
        assert_eq!(
            prepared.bitz.is_some(),
            structured,
            "2^{log_compressions} compressions"
        );
        let forced = prepared.with_structured_opening().unwrap();
        assert!(forced.bitz.is_some(), "2^{log_compressions} compressions, forced");
        assert_eq!(forced.modulus_bits(), 113);
    }
}

/// The dense opening's default claim grid keeps `⌈bits/2⌉ ≤ 13` rows and the
/// 113-bit modulus at both targets, as does the structured opening; 17 rows
/// through `with_dense_claim_rows` pay for themselves with a 110-bit modulus.
/// Every prime of the drawn interval keeps the integer folds below the
/// generator's order, and the modulus is the widest that does whenever the
/// grid sets it (17 rows, structured).
#[test]
fn dense_claim_rows_match_the_modulus_interval() {
    use crate::bitz::Shape;
    for (log_compressions, lambda, rows, bits) in [
        (7, 100, None, 113),
        (8, 100, None, 113),
        (8, 128, None, 113),
        (8, 100, Some(17), 110),
    ] {
        let mut prepared = prepare_sha256_ecdsa(log_compressions, lambda, OuterMode::Split).unwrap();
        if prepared.bitz.is_none() {
            let grid = prepared.h_layout.row_vars + prepared.h_layout.col_vars;
            assert_eq!(prepared.h_layout.row_vars, grid.div_ceil(2).min(13), "2^{log_compressions} at {lambda}");
        }
        if let Some(rows) = rows {
            prepared = prepared.with_dense_claim_rows(rows).unwrap();
            assert_eq!(prepared.h_layout.row_vars, rows, "2^{log_compressions} at {lambda}");
        }
        assert_eq!(prepared.modulus_bits(), bits, "2^{log_compressions} at {lambda}");
        let t = match &prepared.bitz {
            Some(chained) => chained.layout.row_vars,
            None => prepared.h_layout.row_vars,
        };
        let shape = Shape::new(t, 1).unwrap();
        assert!(shape.supports_modulus_bound((1u128 << bits) - 1));
        if rows.is_some() || prepared.bitz.is_some() {
            assert!(!Shape::new(t + 1, 1).unwrap().supports_modulus_bound((1u128 << bits) - 1));
        }
        assert!(super::relation::MODULUS_RANGE.contains(&(1u128 << (bits - 1))));
    }
}

/// 2^9 compressions (512 instances, the tail's reads off the instance-row
/// word) through the structured opening: the proof survives its codec and
/// verifies, a relation prepared for the dense opening rejects it, and a
/// flipped byte is rejected (run with `--ignored`).
#[test]
#[ignore = "2^9 compressions end to end"]
fn bitz_structured_opening_past_128_instances_proves_and_verifies() {
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    let (statement, message) = secp256k1_fixture_at(9);
    let prepare = || {
        prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, 9, 100, OuterMode::Split)
            .unwrap()
            .with_ligerito(LigeritoSelection::JOHNSON)
            .unwrap()
    };
    let dense = prepare();
    let structured = prepare().with_structured_opening().unwrap();
    assert!(dense.bitz.is_none() && structured.bitz.is_some());
    let witness = generate_sha256_ecdsa_witness(&structured, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&structured, &witness).unwrap();
    let proof = prove_sha256_ecdsa(&mut Blake3Transcript::new(), &structured, &statement, &witness, &hint, 4)
        .unwrap();
    let bytes = proof.to_bytes();
    let decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
    let verify = |prepared: &PreparedSha256Ecdsa, proof: &Sha256EcdsaProof| {
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), prepared, &statement, &hint.commitment, proof)
    };
    verify(&structured, &decoded).unwrap();
    eprintln!("2^9 structured proof bytes: {}", bytes.len());
    assert!(verify(&dense, &decoded).is_err(), "the dense relation accepted a structured proof");
    // Structured and logarithmic: the folds' bits committed instead.
    let ladder = crate::bitz::logarithmic::MuLadder::parse("lad:8:3:3:7", 100).unwrap();
    let both = prepare()
        .with_structured_opening()
        .unwrap()
        .with_log_opening(ladder, Some(10))
        .unwrap();
    let log_bytes = prove_sha256_ecdsa(&mut Blake3Transcript::new(), &both, &statement, &witness, &hint, 4)
        .unwrap()
        .to_bytes();
    let log_decoded = Sha256EcdsaProof::from_bytes(&log_bytes).unwrap();
    verify(&both, &log_decoded).unwrap();
    eprintln!("2^9 structured + log proof bytes: {}", log_bytes.len());
    assert!(verify(&structured, &log_decoded).is_err(), "the structured relation accepted a log proof");
    assert!(verify(&both, &decoded).is_err(), "the log relation accepted a plain structured proof");
    // Taller grids (2^18 rows, q < 2^109): their own commitment layout.
    let tall = || prepare().with_structured_opening().unwrap().with_structured_rows(18).unwrap();
    assert_eq!(tall().modulus_bits(), 109);
    let tall_witness = generate_sha256_ecdsa_witness(&tall(), &statement, &message).unwrap();
    let tall_hint = commit_sha256_ecdsa(&tall(), &tall_witness).unwrap();
    for (name, prepared) in [
        ("tall", tall()),
        ("tall + log", tall().with_log_opening(ladder, Some(10)).unwrap()),
    ] {
        let proof = prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &tall_witness, &tall_hint, 4)
            .unwrap();
        let proof_bytes = proof.to_bytes();
        let decoded = Sha256EcdsaProof::from_bytes(&proof_bytes).unwrap();
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &tall_hint.commitment, &decoded)
            .unwrap();
        eprintln!("2^9 structured {name} (2^18 rows) proof bytes: {}", proof_bytes.len());
        assert!(
            verify_sha256_ecdsa(&mut Blake3Transcript::new(), &structured, &statement, &tall_hint.commitment, &decoded)
                .is_err(),
            "the 2^14-row relation accepted a {name} proof"
        );
    }
    for index in [bytes.len() / 3, bytes.len() - 9] {
        let mut tampered = bytes.clone();
        tampered[index] ^= 1;
        if let Ok(proof) = Sha256EcdsaProof::from_bytes(&tampered) {
            assert!(verify(&structured, &proof).is_err(), "byte {index} flipped and accepted");
        }
    }
}

/// 2^8 compressions through the dense bitz opening: proves and verifies
/// (2^23 derived cells; run with `--ignored`).
#[test]
#[ignore = "2^8 compressions end to end"]
fn bitz_dense_opening_proves_and_verifies_at_256_compressions() {
    use crate::transcript::Blake3Transcript;
    use crate::transcript::traits::Transcript;
    let (statement, message) = fixture_at(8);
    let prepared = prepare_sha256_ecdsa(8, 100, OuterMode::Split)
        .unwrap()
        .with_ligerito(crate::ligerito_flock::LigeritoSelection::JOHNSON)
        .unwrap();
    assert!(prepared.bitz.is_none());
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let mut prover_transcript = Blake3Transcript::new();
    let mut verifier_transcript = Blake3Transcript::new();
    let proof = prove_sha256_ecdsa(
        &mut prover_transcript,
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    )
    .unwrap();
    verify_sha256_ecdsa(
        &mut verifier_transcript,
        &prepared,
        &statement,
        &hint.commitment,
        &proof,
    )
    .unwrap();
    assert_eq!(
        prover_transcript.get_challenge::<u128>(),
        verifier_transcript.get_challenge::<u128>()
    );
}

/// 2^8 compressions through BitZ logarithmic on the dense opening: the proof
/// survives its byte codec and verifies, a relation prepared for the plain
/// folds rejects it, and a flipped byte is rejected (run with `--ignored`).
#[test]
#[ignore = "2^8 compressions end to end, both openings"]
fn bitz_log_dense_opening_proves_verifies_and_is_bound_to_its_mode() {
    use crate::bitz::logarithmic::MuLadder;
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    let (statement, message) = fixture_at(8);
    let prepare = || {
        prepare_sha256_ecdsa(8, 100, OuterMode::Split)
            .unwrap()
            .with_ligerito(LigeritoSelection::JOHNSON)
            .unwrap()
    };
    let folds = prepare();
    let log = prepare()
        .with_log_opening(MuLadder::parse("lad:5:3:3:7", 100).unwrap(), None)
        .unwrap();
    // The structured opening (2^7) takes the logarithmic variant too.
    assert!(prepare_sha256_ecdsa(7, 100, OuterMode::Split)
        .unwrap()
        .with_log_opening(MuLadder::parse("lad:5:3:3:7", 100).unwrap(), None)
        .is_ok_and(|p| p.bitz.is_some()));
    let witness = generate_sha256_ecdsa_witness(&log, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&log, &witness).unwrap();
    let prove = |prepared: &PreparedSha256Ecdsa| {
        prove_sha256_ecdsa(&mut Blake3Transcript::new(), prepared, &statement, &witness, &hint, 4)
            .unwrap()
    };
    let verify = |prepared: &PreparedSha256Ecdsa, proof: &Sha256EcdsaProof| {
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), prepared, &statement, &hint.commitment, proof)
    };
    let bytes = prove(&log).to_bytes();
    let decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
    verify(&log, &decoded).unwrap();
    let folds_bytes = prove(&folds).to_bytes();
    eprintln!("2^8 proof bytes: folds {} log {}", folds_bytes.len(), bytes.len());
    assert!(verify(&folds, &decoded).is_err(), "the folds' relation accepted a log proof");
    for index in [bytes.len() / 3, bytes.len() - 9] {
        let mut tampered = bytes.clone();
        tampered[index] ^= 1;
        if let Ok(proof) = Sha256EcdsaProof::from_bytes(&tampered) {
            assert!(verify(&log, &proof).is_err(), "byte {index} flipped and accepted");
        }
    }
}

/// Proof bytes of the dense opening at λ = 100 on secp256k1: plain folds
/// (the relation's own claim grid) against BitZ logarithmic over its claim
/// rows `t`, recursive split `a` and fold-bit ladder rate, every proof
/// verified, with the logarithmic proof's per-part split. Message sizes from
/// `BITZ_SWEEP_SIZES` (default `8,10,12`), witness ladder rates from
/// `BITZ_SWEEP_RATES` (exponents, default `3,5`), claim rows from
/// `BITZ_SWEEP_T` (default `12,14,15,16,17`), fold-bit rates from
/// `BITZ_SWEEP_R0` (default `5,6,7,8`). Run with `--ignored --nocapture`.
#[test]
#[ignore = "parameter sweep"]
fn bitz_log_dense_size_sweep() {
    use crate::bitz::logarithmic::{MuLadder, take_last_sizes};
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    let list = |name: &str, default: &str| -> Vec<usize> {
        std::env::var(name)
            .unwrap_or_else(|_| default.into())
            .split(',')
            .filter(|v| !v.trim().is_empty())
            .map(|v| v.trim().parse().unwrap())
            .collect()
    };
    for i in list("BITZ_SWEEP_SIZES", "8,10,12") {
        let (statement, message) = secp256k1_fixture_at(i as u8);
        for rate in list("BITZ_SWEEP_RATES", "3,5") {
            let selection = LigeritoSelection::CustomJohnson { log_inv_rate: rate, initial_k: 4 };
            let prepare = || {
                prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, 100, OuterMode::Split)
                    .unwrap()
                    .with_ligerito(selection)
                    .unwrap()
            };
            let bytes = |prepared: &PreparedSha256Ecdsa| -> std::result::Result<usize, String> {
                let witness = generate_sha256_ecdsa_witness(prepared, &statement, &message)
                    .map_err(|e| format!("{e:?}"))?;
                let hint = commit_sha256_ecdsa(prepared, &witness).map_err(|e| format!("{e:?}"))?;
                let proof = prove_sha256_ecdsa(&mut Blake3Transcript::new(), prepared, &statement, &witness, &hint, 4)
                    .map_err(|e| format!("{e:?}"))?;
                verify_sha256_ecdsa(&mut Blake3Transcript::new(), prepared, &statement, &hint.commitment, &proof)
                    .map_err(|e| format!("verify: {e:?}"))?;
                Ok(proof.to_bytes().len())
            };
            let folds = prepare();
            let (t0, s0) = (folds.h_layout.row_vars, folds.h_layout.col_vars);
            eprintln!(
                "SWEEP i={i} rate={rate} folds t={t0} s={s0} bytes={} fold_bytes={}",
                bytes(&folds).unwrap(),
                16usize << s0
            );
            let bits = t0 + s0;
            // Plain folds on a taller claim grid (a narrower modulus, ground).
            for t in list("BITZ_SWEEP_FOLD_T", "") .into_iter() {
                if t >= bits {
                    continue;
                }
                let result = prepare()
                    .with_dense_claim_rows(t)
                    .map_err(|e| format!("{e:?}"))
                    .and_then(|p| {
                        let q_bits = p.modulus_bits();
                        let grind: u32 = p.security().map(|s| s.blocks.iter().map(|b| b.grinding_bits).sum()).unwrap_or(0);
                        bytes(&p).map(|b| (b, q_bits, grind))
                    });
                match result {
                    Ok((b, q_bits, grind)) => eprintln!(
                        "SWEEP i={i} rate={rate} foldsT t={t} s={} q_bits={q_bits} grind_sum={grind} bytes={b} fold_bytes={}",
                        bits - t,
                        16usize << (bits - t)
                    ),
                    Err(e) => eprintln!("SWEEP i={i} rate={rate} foldsT t={t} ERR {e}"),
                }
            }
            for t in list("BITZ_SWEEP_T", "12,14,15,16,17") {
                if t >= bits {
                    continue;
                }
                for r0 in list("BITZ_SWEEP_R0", "5,6,7,8") {
                    for a in [None, Some(t.saturating_sub(7))] {
                        let ladder = MuLadder::parse(&format!("lad:{r0}:3:3:7"), 100).unwrap();
                        let prepared = prepare()
                            .with_dense_claim_rows(t)
                            .and_then(|p| p.with_log_opening(ladder, a));
                        let result = prepared.map_err(|e| format!("{e:?}")).and_then(|p| bytes(&p));
                        match result {
                            Ok(b) => eprintln!(
                                "SWEEP i={i} rate={rate} log t={t} s={} r0={r0} a={a:?} bytes={b} parts={:?}",
                                bits - t,
                                take_last_sizes()
                            ),
                            Err(e) => eprintln!("SWEEP i={i} rate={rate} log t={t} r0={r0} a={a:?} ERR {e}"),
                        }
                    }
                }
            }
        }
    }
}

/// Proof bytes by part (`PART` lines, which sum to the encoded proof).
/// `BITZ_BREAKDOWN` is a comma list of `i:rate[:opener[:lambda[:regime]]]`:
/// `i` = log2 of the compressions, `rate` = the Ligerito inverse-rate
/// exponent, opener `d` (default) or `sN` (structured opening with 2^N claim
/// rows; bare `s` keeps its 2^14), `lambda` the security target (default
/// 100), regime `j` (Johnson, default), `u` (unique decoding with fold
/// grinding) or `x` (Johnson with the Ligerito challenges in GF(2^256)), and
/// `split` for a split projection modulus (`with_split_modulus`).
#[test]
#[ignore = "diagnostic: proof-size breakdown"]
fn bitz_proof_size_breakdown() {
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    let spec = std::env::var("BITZ_BREAKDOWN").unwrap_or_else(|_| "8:3".into());
    for item in spec.split(',').filter(|v| !v.trim().is_empty()) {
        let fields: Vec<&str> = item.trim().split(':').collect();
        let i: usize = fields[0].parse().unwrap();
        let rate: usize = fields[1].parse().unwrap();
        let opener = fields.get(2).copied().unwrap_or("d");
        let lambda: u32 = fields.get(3).map_or(100, |v| v.parse().unwrap());
        let regime = fields.get(4).copied().unwrap_or("j");
        let split = fields.get(5).is_some_and(|v| *v == "split");
        let selection = match regime {
            "u" => LigeritoSelection::CustomUdr { log_inv_rate: rate, initial_k: 4, fold_grinding: true },
            "x" => LigeritoSelection::CustomJohnsonExt { log_inv_rate: rate, initial_k: 4 },
            _ => LigeritoSelection::CustomJohnson { log_inv_rate: rate, initial_k: 4 },
        };
        let (statement, message) = secp256k1_fixture_at(i as u8);
        // A configuration the security accounting refuses (Johnson past its
        // level-0 OOD ceiling, say) is reported and skipped.
        let prepared =
            prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, lambda, OuterMode::Split)
                .and_then(|p| p.with_ligerito(selection));
        let prepared = prepared.and_then(|p| if split { p.with_split_modulus() } else { Ok(p) });
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("SKIP {item}: {error:?}");
                continue;
            }
        };
        if let Some(rows) = opener.strip_prefix('s') {
            prepared = prepared.with_structured_opening().unwrap();
            if !rows.is_empty() {
                prepared = prepared.with_structured_rows(rows.parse().unwrap()).unwrap();
            }
        }
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
        crate::bitz::record_size_marks(true);
        let proof =
            prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &witness, &hint, 4)
                .unwrap();
        let marks = crate::bitz::take_size_marks();
        crate::bitz::record_size_marks(false);
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, &proof)
            .unwrap();

        let mut tag = format!("i={i} rate={rate} opener={opener}");
        if lambda != 100 {
            tag += &format!(" lambda={lambda}");
        }
        match regime {
            "u" => tag += " regime=udr",
            "x" => tag += " regime=ext",
            _ => {}
        }
        if split {
            tag += " modulus=split";
        }
        // The grinding schedule: each block's raw soundness bits, its
        // grinding bits and how often it occurs per proof.
        for block in &prepared.security().unwrap().blocks {
            eprintln!(
                "GRIND {tag} label={} raw_bits={:.1} grinding={} occurrences={}",
                block.label,
                -block.failure_probability_bound.log2(),
                block.grinding_bits,
                block.max_occurrences
            );
        }
        let parts = proof
            .size_breakdown(prepared.ligerito_configuration().extension(), &marks)
            .unwrap();
        let total = proof.to_bytes().len();
        for (part, bytes) in &parts {
            eprintln!("PART {tag} part={part} bytes={bytes}");
        }
        let accounted: usize = parts.iter().map(|(_, bytes)| bytes).sum();
        eprintln!("BREAKDOWN {tag} total={total} accounted={accounted}");
        assert_eq!(accounted, total, "{tag}");
    }
}

/// Johnson-regime Ligerito with its challenges in GF(2^256) (`ext:3:4`)
/// reaches the 128-bit target that its GF(2^128) form cannot (level 0's
/// out-of-domain binding is field-limited there): the structured (2^7) and
/// dense (2^8) openings prove and verify through the codec, the Round 0
/// runs over the extension, and a tampered `Y` coordinate of its value is
/// rejected.
#[test]
#[ignore = "end-to-end SHA-256 + ECDSA at 128 bits; run with --ignored"]
fn johnson_over_gf2_256_proves_at_128_bits() {
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    for i in [7usize, 8] {
        let (statement, message) = secp256k1_fixture_at(i as u8);
        let prepared =
            prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, 128, OuterMode::Split)
                .unwrap()
                .with_ligerito(LigeritoSelection::CustomJohnsonExt { log_inv_rate: 3, initial_k: 4 })
                .unwrap();
        assert!(prepared.ligerito_configuration().extension());
        let security = prepared.security().unwrap();
        assert!(security.compute_economic_security_bits() >= 128.0 - 1e-9, "2^{i}");
        // The GF(2^128) form of the same profile is refused at 128 bits.
        assert!(
            prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, 128, OuterMode::Split)
                .unwrap()
                .with_ligerito(LigeritoSelection::CustomJohnson { log_inv_rate: 3, initial_k: 4 })
                .is_err()
        );
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
        let proof =
            prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &witness, &hint, 4)
                .unwrap();
        let bytes = proof.to_bytes();
        let decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.to_bytes(), bytes);
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, &decoded)
            .unwrap();
        let round = decoded.opening.ood.clone().expect("Johnson runs Round 0");
        assert!(round.y_ext.is_some(), "Round 0 over the extension");
        let mut bad = decoded.clone();
        bad.opening.ood = Some(crate::ligerito_flock::OodRound {
            y_ext: round.y_ext.map(|v| v + field::Gf128::ONE),
            ..round
        });
        assert!(
            verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, &bad)
                .is_err(),
            "2^{i}: tampered Round-0 value"
        );
        eprintln!("EXT i={i} bytes={}", bytes.len());
    }
}

/// A split projection modulus (`with_split_modulus`, `q ∈ [2^125, 2^126)`)
/// with the GF(2^256) Ligerito opening: the Spartan side's challenge terms
/// clear 128 bits with at most a few bits of grinding, the structured (2^7)
/// and dense (2^8) openings take their row weights in halves, and the proof
/// round-trips through the codec and verifies; a flipped fold byte fails.
#[test]
#[ignore = "end-to-end SHA-256 + ECDSA with a split modulus; run with --ignored"]
fn split_modulus_proves_at_128_bits_with_little_grinding() {
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    for i in [7usize, 8] {
        let (statement, message) = secp256k1_fixture_at(i as u8);
        let prepared =
            prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, 128, OuterMode::Split)
                .unwrap()
                .with_ligerito(LigeritoSelection::CustomJohnsonExt { log_inv_rate: 3, initial_k: 4 })
                .unwrap()
                .with_split_modulus()
                .unwrap();
        assert!(prepared.split_modulus());
        assert_eq!(prepared.projection_bits(), 126);
        let security = prepared.security().unwrap();
        assert!(security.compute_economic_security_bits() >= 128.0 - 1e-9, "2^{i}");
        for block in &security.blocks {
            if ["prime+tau", "rho+sigma+gamma", "outer-round", "inner-round"].contains(&block.label.as_str()) {
                assert!(block.grinding_bits <= 12, "2^{i}: {} grinds {} bits", block.label, block.grinding_bits);
            }
        }
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
        let proof =
            prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &witness, &hint, 4)
                .unwrap();
        assert!(proof.modulus >= 1u128 << 125 && proof.modulus < 1u128 << 126, "2^{i}");
        let bytes = proof.to_bytes();
        let decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.to_bytes(), bytes);
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, &decoded)
            .unwrap();
        // The opening's first records are its folds: flip one bit of one.
        let mut bad = decoded.clone();
        let narg = &mut bad.opening.transcript.narg_string;
        let at = narg.len() / 3;
        narg[at] ^= 1;
        assert!(
            verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, &bad)
                .is_err(),
            "2^{i}: tampered opening"
        );
        eprintln!("SPLIT i={i} bytes={}", bytes.len());
    }
}

/// Strategy 2 (`with_reduced_modulus`) at 2^7: the PIOP modulus from
/// `[2^125, 2^126)` (Spartan blocks grind at most 12 bits) and Round 1's prime
/// from `[2^106, q_max]` with `q_max` the 14-row fold gate's largest modulus;
/// against a `2^274` defect (2^22 claim cells, `(q_1 − 1)^2 < 2^252`) at most
/// two of those primes divide it, so the draw errs with probability at most
/// `2^-106.68` and lacks 21.31 bits at λ = 128: the proof of work asks for
/// 21 + 20/64 bits, not 22.
#[test]
fn reduced_modulus_grinds_21_31_bits_before_round1_at_2_7() {
    use crate::ligerito_flock::LigeritoSelection;
    let prepared =
        prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, 7, 128, OuterMode::Split)
            .unwrap()
            .with_ligerito(LigeritoSelection::CustomJohnsonExt { log_inv_rate: 3, initial_k: 4 })
            .unwrap()
            .with_reduced_modulus()
            .unwrap();
    assert!(prepared.reduce_modulus());
    assert_eq!(prepared.projection_bits(), 126);
    assert_eq!(prepared.opening_rows(), 14);
    assert_eq!(prepared.opening_claim_bits(), 22);
    let (min, max) = prepared.round1_interval();
    assert_eq!(min, 1u128 << 106);
    let gate = (1u128 << 14) + 1;
    assert!((max - 1).checked_mul(gate).unwrap() <= u128::MAX - 1);
    assert!(max.checked_mul(gate).is_none_or(|v| v > u128::MAX - 1));
    let security = prepared.security().unwrap();
    assert!(security.compute_economic_security_bits() >= 128.0 - 1e-9);
    let round1 = security.blocks.iter().find(|b| b.label == "round1-prime").unwrap();
    assert_eq!(round1.difficulty.bits(), 21.3125);
    assert_eq!(round1.grinding_bits, 22);
    assert!(-round1.failure_probability_bound.log2() > 106.6);
    assert!(-round1.failure_probability_bound.log2() + round1.difficulty.bits() >= 128.0);
    for block in &security.blocks {
        if ["prime+tau", "rho+sigma+gamma", "outer-round", "inner-round"].contains(&block.label.as_str()) {
            assert!(block.grinding_bits <= 12, "{} grinds {} bits", block.label, block.grinding_bits);
        }
    }
    // The split and reduced modes exclude each other.
    assert!(prepared.with_split_modulus().is_err());
}

/// Strategy 2 end to end at 128 bits with the GF(2^256) Ligerito opening:
/// structured (2^7) and dense (2^8) openings, codec round trip, and the
/// verifier refuses a shifted Round-1 value, a wrong nonce and a missing
/// Round 1.
#[test]
#[ignore = "end-to-end SHA-256 + ECDSA with Round 1 (Strategy 2); run with --ignored"]
fn reduced_modulus_proves_at_128_bits() {
    use crate::ligerito_flock::LigeritoSelection;
    use crate::transcript::Blake3Transcript;
    use crypto_bigint::U384;
    for i in [7usize, 8] {
        let (statement, message) = secp256k1_fixture_at(i as u8);
        let prepared =
            prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, i, 128, OuterMode::Split)
                .unwrap()
                .with_ligerito(LigeritoSelection::CustomJohnsonExt { log_inv_rate: 3, initial_k: 4 })
                .unwrap()
                .with_reduced_modulus()
                .unwrap();
        let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
        let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
        let proof =
            prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &witness, &hint, 4)
                .unwrap();
        assert!(proof.modulus >= 1u128 << 125 && proof.modulus < 1u128 << 126, "2^{i}");
        assert!(proof.round1.is_some(), "2^{i}");
        let bytes = proof.to_bytes();
        let decoded = Sha256EcdsaProof::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.to_bytes(), bytes);
        let verify = |p: &Sha256EcdsaProof| {
            verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, p)
        };
        verify(&decoded).unwrap();
        let mut bad = decoded.clone();
        let round1 = bad.round1.as_mut().unwrap();
        let shifted = U384::from_le_slice(&round1.value).wrapping_add(&U384::ONE);
        round1.value.copy_from_slice(shifted.to_le_bytes().as_ref());
        assert!(verify(&bad).is_err(), "2^{i}: Round-1 value + 1");
        let mut bad = decoded.clone();
        bad.round1.as_mut().unwrap().nonce ^= 1;
        assert!(verify(&bad).is_err(), "2^{i}: Round-1 nonce");
        let mut bad = decoded.clone();
        bad.round1 = None;
        assert!(verify(&bad).is_err(), "2^{i}: no Round 1");
        eprintln!("REDUCE i={i} bytes={}", bytes.len());
    }
}

/// At λ = 100 Round 1 needs no grinding, so a value shifted by `q_1` passes
/// the range and residue checks and the (empty) boundary: the opening, over
/// the prime the shifted value draws, must refuse it.
#[test]
#[ignore = "end-to-end SHA-256 + ECDSA with Round 1 (Strategy 2); run with --ignored"]
fn reduced_modulus_refuses_a_value_shifted_by_the_modulus() {
    use crate::transcript::Blake3Transcript;
    use crypto_bigint::U384;
    let (statement, message) = secp256k1_fixture_at(7);
    let prepared =
        prepare_sha256_ecdsa_on(EcdsaCircuit::Secp256k1BiniusMatched, 7, 100, OuterMode::Split)
            .unwrap()
            .with_reduced_modulus()
            .unwrap();
    let security = prepared.security().unwrap();
    let round1 = security.blocks.iter().find(|b| b.label == "round1-prime").unwrap();
    assert_eq!(round1.grinding_bits, 0);
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let proof =
        prove_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &witness, &hint, 4)
            .unwrap();
    let verify = |p: &Sha256EcdsaProof| {
        verify_sha256_ecdsa(&mut Blake3Transcript::new(), &prepared, &statement, &hint.commitment, p)
    };
    verify(&proof).unwrap();
    let mut bad = proof.clone();
    let round1 = bad.round1.as_mut().unwrap();
    let shifted = U384::from_le_slice(&round1.value).wrapping_add(&U384::from_u128(proof.modulus));
    round1.value.copy_from_slice(shifted.to_le_bytes().as_ref());
    let error = verify(&bad).unwrap_err();
    assert!(!error.to_string().contains("Round 1"), "the shift must pass Round 1's checks: {error}");
}

/// Grinding cost per hash (`HASHRATE` lines): the Spartan boundary search,
/// sixteen 20-bit searches on one thread and on ten. A search's work is its
/// smallest valid nonce plus one, a draw with mean `2^bits`.
#[test]
#[ignore = "diagnostic: grinding hash rate"]
fn grinding_hash_rate() {
    use crate::piop::spartan::grinding::grind_and_absorb_in_domain;
    use crate::transcript::Blake3Transcript;
    for threads in [1, 10] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        let (hashes, seconds) = pool.install(|| {
            let mut transcript = Blake3Transcript::new();
            let started = std::time::Instant::now();
            let hashes: u64 = (0..16)
                .map(|index| grind_and_absorb_in_domain(&mut transcript, b"bitz/hash-rate-probe", index, 20).unwrap() + 1)
                .sum();
            (hashes, started.elapsed().as_secs_f64())
        });
        eprintln!(
            "HASHRATE threads={threads} hashes={hashes} seconds={seconds:.4} ns_per_hash={:.2}",
            seconds * 1e9 / hashes as f64
        );
    }
}

#[test]
fn dense_secp256k1_all_rows_preserves_the_128_profile() {
    use crate::transcript::Blake3Transcript;
    let (statement, message) = secp256k1_fixture_at(8);
    let prepared = prepare_sha256_ecdsa_on(
        EcdsaCircuit::Secp256k1BiniusMatched,
        8,
        128,
        OuterMode::AllRows,
    )
    .unwrap();
    assert!(prepared.bitz.is_none());
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let hint = commit_sha256_ecdsa(&prepared, &witness).unwrap();
    let proof = prove_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &witness,
        &hint,
        4,
    )
    .unwrap();
    let decoded = Sha256EcdsaProof::from_bytes(&proof.to_bytes()).unwrap();
    verify_sha256_ecdsa(
        &mut Blake3Transcript::new(),
        &prepared,
        &statement,
        &hint.commitment,
        &decoded,
    )
    .unwrap();
}

/// The little-endian eq tensor of `point` over GF(2^128): entry `i` is
/// `Π_j (point[j] if bit j of i is set, else 1 + point[j])`.
fn gf_eq(point: &[field::Gf128]) -> Vec<field::Gf128> {
    let mut eq = vec![field::Gf128::ONE];
    for &p in point {
        let high: Vec<_> = eq.iter().map(|&e| e * p).collect();
        for e in &mut eq {
            *e *= p + field::Gf128::ONE;
        }
        eq.extend(high);
    }
    eq
}

/// The structured bitz opening's 15 to 17 tensors sum to the dense
/// transpose `Mᵀ(u1 ⊗ u2)` on every committed cell of the block layout: each
/// source's weight at its own cell, zero on every cell that holds no source
/// (the mirrors of the SHA rows and of the aliased tail rows, the rows past
/// the tail's end), as the forest's structured weights are pinned against
/// the generic ones (`chained_compact_tail_weights_and_planes_match_generic`
/// in `ligerito_flock`). First the eq tensor of a random point against the
/// dense virtual statement, then random weights that are no tensor against
/// the map's columns; P-256 at 2^3 in both outer modes, at 2^6 and 2^7 (the
/// tail inside chunk 1), secp256k1 at 2^3.
#[test]
fn chained_structured_weights_equal_the_dense_transpose() {
    use crate::piop::spartan::protocol::bitz_generator;
    use crate::bitz::{
        BitZParams, ChainedStatement, LinearClaim, OpeningQuery, Shape, VirtualStatement,
        chained::LOG_ROWS, params::LinearClaimGf,
    };
    use field::Gf128 as Gf;
    let mut state = 0x1234_5678_9abc_def1u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut random = move || Gf::new(next(), next());
    let q = (1u128 << 100) - 15;
    for (circuit, log_n, mode, grid_rows) in [
        (EcdsaCircuit::P256Paper, 3, OuterMode::Split, 14),
        (EcdsaCircuit::P256Paper, 3, OuterMode::AllRows, 14),
        (EcdsaCircuit::P256Paper, 6, OuterMode::Split, 14),
        (EcdsaCircuit::P256Paper, 7, OuterMode::Split, 14),
        (EcdsaCircuit::Secp256k1BiniusMatched, 3, OuterMode::Split, 14),
        // Past 128 instances: aligned aliases at 2^8, unaligned at 2^9.
        (EcdsaCircuit::Secp256k1BiniusMatched, 8, OuterMode::Split, 14),
        (EcdsaCircuit::Secp256k1BiniusMatched, 9, OuterMode::Split, 14),
        // Taller grids: the top instance bits in the row index.
        (EcdsaCircuit::P256Paper, 6, OuterMode::Split, 16),
        (EcdsaCircuit::Secp256k1BiniusMatched, 8, OuterMode::Split, 18),
        (EcdsaCircuit::Secp256k1BiniusMatched, 9, OuterMode::Split, 18),
    ] {
        let case = format!("{circuit:?} 2^{log_n} {mode:?} 2^{grid_rows} rows");
        let mut prepared = prepare_sha256_ecdsa_on(circuit, log_n, 100, mode)
            .unwrap()
            .with_structured_opening()
            .unwrap();
        if grid_rows > LOG_ROWS {
            prepared = prepared.with_structured_rows(grid_rows).unwrap();
        }
        let g = &prepared
            .bitz
            .as_ref()
            .expect("structured opening")
            .geometry;
        let shape = g.shape().unwrap();
        let (rows, blocks) = (shape.rows(), shape.columns());
        let params = BitZParams::new(shape, q, bitz_generator().into()).unwrap();
        let zero = LinearClaim::new(&params, vec![0; rows], vec![0; blocks], 0).unwrap();
        let statement = ChainedStatement::new(
            params,
            g.clone(),
            prepared.map.chained_packed_source().unwrap(),
            prepared.map.chained_packed_source_tail().unwrap(),
            prepared.map.digest(),
            &zero,
        )
        .unwrap();
        // `Σ_k rows_k ⊗ cols_k`, committed cell `block·rows + row`.
        let structured = |u1: Vec<Gf>, u2: Vec<Gf>| -> Vec<Gf> {
            let query = OpeningQuery::InnerProduct {
                claim: LinearClaimGf::from_shape(&shape, u1, u2, Gf::ZERO).unwrap(),
            };
            let Ok(OpeningQuery::InnerProductSum { claim }) = statement.transpose_query(query)
            else {
                panic!("{case}: the structured transpose is a sum of tensors");
            };
            let tensors = claim.terms().len();
            let most = if grid_rows > LOG_ROWS { 24 } else { 17 };
            assert!((15..=most).contains(&tensors), "{case}: {tensors} tensors");
            let mut weights = vec![Gf::ZERO; rows * blocks];
            for (row_vector, block_vector) in claim.terms() {
                for (block, &c) in block_vector.iter().enumerate() {
                    if !c.is_zero() {
                        let column = &mut weights[block * rows..(block + 1) * rows];
                        for (w, &r) in column.iter_mut().zip(row_vector) {
                            *w += r * c;
                        }
                    }
                }
            }
            weights
        };
        // Every live source's committed cell, no two on one cell.
        let live = prepared.live_source_bits();
        let mut owner = vec![usize::MAX; rows * blocks];
        let cells: Vec<usize> = (0..live)
            .map(|s| {
                let (row, block) = if s == 0 {
                    g.committed_tail_position(0)
                } else if s < g.f_offset {
                    g.committed_sha_position((s - 1) / g.local_cells, (s - 1) % g.local_cells)
                } else {
                    g.committed_tail_position(s - g.f_offset + g.aliases)
                };
                let cell = block * rows + row;
                assert_eq!(
                    owner[cell],
                    usize::MAX,
                    "{case}: two sources on cell of source {s}"
                );
                owner[cell] = s;
                cell
            })
            .collect();
        let check = |weights: &[Gf], expected: &dyn Fn(usize) -> Gf, pass: &str| {
            for (s, &cell) in cells.iter().enumerate() {
                assert_eq!(weights[cell], expected(s), "{case}, {pass}: source {s}");
            }
            for (cell, w) in weights.iter().enumerate() {
                assert!(
                    owner[cell] != usize::MAX || w.is_zero(),
                    "{case}, {pass}: cell (row {}, block {}) holds no source but is weighted",
                    cell % rows,
                    cell / rows
                );
            }
        };

        // The eq tensor over the native derived index, split as the block
        // grid splits it, against the dense statement's weights.
        let (k, e) = (g.log_instances, g.extra_rows);
        let point: Vec<Gf> = (0..g.native_bits).map(|_| random()).collect();
        let mut low = point[k..k + LOG_ROWS].to_vec();
        low.extend_from_slice(&point[k - e..k]);
        let mut high = point[..k - e].to_vec();
        high.extend_from_slice(&point[k + LOG_ROWS..]);
        let t_h = prepared.h_layout.row_vars;
        let derived = Shape::new(t_h, prepared.h_layout.col_vars).unwrap();
        let committed = Shape::new(prepared.f_layout.row_vars, prepared.f_layout.col_vars).unwrap();
        let native_params = BitZParams::new(derived, q, bitz_generator().into()).unwrap();
        let native_zero = LinearClaim::new(
            &native_params,
            vec![0; derived.rows()],
            vec![0; derived.columns()],
            0,
        )
        .unwrap();
        let dense =
            VirtualStatement::new(native_params, committed, &prepared.map, &native_zero).unwrap();
        let query = OpeningQuery::InnerProduct {
            claim: LinearClaimGf::from_shape(
                &derived,
                gf_eq(&point[..t_h]),
                gf_eq(&point[t_h..]),
                Gf::ZERO,
            )
            .unwrap(),
        };
        let Ok(OpeningQuery::InnerProduct { claim }) = dense.transpose_query(query) else {
            panic!("{case}: the dense transpose is one single-column claim");
        };
        let dense = claim.row_weights();
        assert!(
            dense[live..].iter().all(|w| w.is_zero()),
            "{case}: a padding source is weighted"
        );
        check(
            &structured(gf_eq(&low), gf_eq(&high)),
            &|s| dense[s],
            "eq tensor",
        );

        // Weights that are no tensor, against `Σ_{d ∈ column_rows(s)} u1·u2`.
        let u1: Vec<Gf> = (0..rows).map(|_| random()).collect();
        let u2: Vec<Gf> = (0..blocks).map(|_| random()).collect();
        let by_columns = |s: usize| -> Gf {
            prepared
                .map
                .column_rows(s)
                .into_iter()
                .flatten()
                .map(|d| {
                    let (row, block) = g.derived_position(d);
                    u1[row] * u2[block]
                })
                .sum()
        };
        check(
            &structured(u1.clone(), u2.clone()),
            &by_columns,
            "random weights",
        );
    }
}

/// The dense statement's transposed weights (`Sha256EcdsaMap::transpose_weights`,
/// instance by instance) equal the generic sum over `column_rows` at every
/// committed cell, for weights that are no tensor, on both circuits.
#[test]
fn dense_transpose_weights_match_the_column_rows() {
    use field::Gf128 as Gf;
    let mut state = 0x0f1e_2d3c_4b5a_6978u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut random = move || Gf::new(next(), next());
    for (circuit, log_n, mode) in [
        (EcdsaCircuit::P256Paper, 3, OuterMode::Split),
        (EcdsaCircuit::P256Paper, 4, OuterMode::AllRows),
        (EcdsaCircuit::Secp256k1BiniusMatched, 3, OuterMode::Split),
    ] {
        let prepared = prepare_sha256_ecdsa_on(circuit, log_n, 100, mode).unwrap();
        let map = &prepared.map;
        let t = prepared.h_layout.row_vars;
        let row_w: Vec<Gf> = (0..1usize << t).map(|_| random()).collect();
        let col_w: Vec<Gf> = (0..1usize << prepared.h_layout.col_vars).map(|_| random()).collect();
        let fast = map
            .transpose_weights(&row_w, &col_w, t, map.cols())
            .expect("the map transposes its own grid");
        for (s, &w) in fast.iter().enumerate() {
            let slow: Gf = map
                .column_rows(s)
                .into_iter()
                .flatten()
                .map(|d| row_w[d & ((1 << t) - 1)] * col_w[d >> t])
                .sum();
            assert_eq!(w, slow, "{circuit:?} 2^{log_n} {mode:?}: committed cell {s}");
        }
    }
}

/// A committed cell that holds no source cannot carry a derived bit: with
/// the hole bit set in the commitment and the bit it mirrors flipped in the
/// derived grid, the claim (true for the tampered grid, false for `M·f`) is
/// refused by the prover or by `verify_chained`, for the three kinds of
/// hole (an aliased tail row, an SHA row above the boundary, a row past the
/// tail's end). The honest grids prove and verify.
#[test]
fn chained_hole_cells_cannot_carry_a_derived_bit() {
    use crate::bitz::{
        BitZParams, BitZProver, BitZVerifier, ChainedStatement, LinearClaim, Pcs, WINDOW,
        build_prover, build_verifier,
        fold::{fold_columns, reconstruct},
    };
    use flock_core::pcs::ligerito::LigeritoProfile;

    let (statement, message) = fixture();
    let prepared = prepare_sha256_ecdsa(3, 100, OuterMode::Split)
        .unwrap()
        .with_ligerito(crate::ligerito_flock::LigeritoSelection::JOHNSON)
        .unwrap();
    let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &message).unwrap();
    let chained = prepared.bitz.as_ref().expect("structured opening");
    let g = &chained.geometry;
    let shape = g.shape().unwrap();
    let honest_f = g.committed_rows(&prepared.f_layout, &witness.f_rows);
    let honest_h = g.derived_rows(&prepared.h_layout, &witness.h_rows);
    let bit =
        |rows: &[Vec<u64>], (row, block): (usize, usize)| rows[block][row / 64] >> (row % 64) & 1;
    let flip = |rows: &mut [Vec<u64>], (row, block): (usize, usize)| {
        rows[block][row / 64] ^= 1u64 << (row % 64);
    };

    let q: u128 = (1u128 << 100) - 15;
    let params = BitZParams::new(
        shape,
        q,
        crate::piop::spartan::protocol::bitz_generator().into(),
    )
    .unwrap();
    let pcs =
        Pcs::with_security(&shape, chained.ligerito.security(), LigeritoProfile::Fast).unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut residue = move || ((u128::from(next()) << 64) | u128::from(next())) % q;
    let row_weights: Vec<u128> = (0..shape.rows()).map(|_| residue()).collect();
    let col_weights: Vec<u128> = (0..shape.columns()).map(|_| residue()).collect();
    let unresolved =
        LinearClaim::new(&params, row_weights.clone(), col_weights.clone(), 0).unwrap();
    let target_of =
        |h: &[Vec<u64>]| reconstruct(&unresolved, &fold_columns(&shape, h, &row_weights), q);
    // Proves the claim on `h` against the commitment to `f`; `Ok` iff both
    // roles accept.
    let open = |f: &[Vec<u64>], h: &[Vec<u64>]| -> bool {
        let claim = LinearClaim::new(
            &params,
            row_weights.clone(),
            col_weights.clone(),
            target_of(h),
        )
        .unwrap();
        let statement = ChainedStatement::new(
            params,
            g.clone(),
            prepared.map.chained_packed_source().unwrap(),
            prepared.map.chained_packed_source_tail().unwrap(),
            prepared.map.digest(),
            &claim,
        )
        .unwrap();
        let (root, hint) = pcs.commit(&shape, f.to_vec()).unwrap();
        let mut prover = build_prover(b"chained-holes", b"instance");
        if BitZProver::new(params, WINDOW)
            .prove_chained(&statement, &pcs, &hint, h, &mut prover, None)
            .is_err()
        {
            return false;
        }
        let proof = prover.finish();
        BitZVerifier::new(params, WINDOW)
            .verify_chained(
                &statement,
                &pcs,
                root,
                build_verifier(b"chained-holes", b"instance", &proof),
                None,
            )
            .is_ok()
    };
    assert!(
        open(&honest_f, &honest_h),
        "the honest grids prove and verify"
    );

    let honest_target = target_of(&honest_h);
    for (name, hole, mirror) in [
        (
            "aliased tail row 1",
            g.committed_tail_position(1),
            g.derived_position(g.h_offset + 1),
        ),
        (
            "instance 0's local row 2^14",
            (0, g.sha_blocks),
            (0, g.instances),
        ),
        (
            "past the tail's end",
            g.committed_tail_position(g.tail_rows + 3),
            g.derived_position(g.h_offset + g.tail_rows + 3),
        ),
    ] {
        let (mut f, mut h) = (honest_f.clone(), honest_h.clone());
        assert_eq!(
            bit(&f, hole),
            0,
            "{name}: the honest layout leaves the hole at zero"
        );
        flip(&mut f, hole);
        flip(&mut h, mirror);
        assert_ne!(
            target_of(&h),
            honest_target,
            "{name}: the claim is false for M·f"
        );
        assert!(!open(&f, &h), "{name}: a hole cell carried a derived bit");
    }
}

/// With the structured bitz opening the sources are committed and opened
/// under the block layout's ladder, one variable wider than the native one
/// from 2^6 compressions on; the security accounting, Round 0 and the
/// ladder the statement binds are that ladder's, as on the forest path they
/// are the committing ladder's.
#[test]
fn bitz_security_uses_the_committed_ladder() {
    use crate::ligerito_flock::{LigeritoSelection, grinding_plan::GrindingPlan};
    for circuit in EcdsaCircuit::ALL {
        for exponent in 4..=7 {
            for selection in [
                LigeritoSelection::JOHNSON,
                LigeritoSelection::parse("custom:3:4", 100).unwrap(),
            ] {
                let case = format!("{circuit:?} 2^{exponent} {}", selection.name());
                let prepared = prepare_sha256_ecdsa_on(circuit, exponent, 100, OuterMode::Split)
                    .unwrap()
                    .with_ligerito(selection)
                    .unwrap();
                let chained = prepared.bitz.as_ref().expect("structured opening");
                if exponent >= 6 {
                    assert_eq!(
                        chained.ligerito.security().m,
                        prepared.ligerito.security().m + 1,
                        "{case}"
                    );
                }
                assert_eq!(
                    prepared.ligerito_configuration().digest(),
                    chained.ligerito.digest(),
                    "{case}"
                );
                let security = prepared.security().unwrap();
                let round0 = security
                    .blocks
                    .iter()
                    .find(|b| b.label == "step0:ood-draw")
                    .expect("Johnson ladders run Round 0");
                assert_eq!(
                    round0.failure_probability_bound,
                    2f64.powf(-chained.ligerito.ood_bits().unwrap()),
                    "{case}"
                );
                let plan = GrindingPlan::resolve(chained.ligerito.security(), 100).unwrap();
                let flock: Vec<_> = security
                    .blocks
                    .iter()
                    .filter(|b| b.label.starts_with("flock/"))
                    .map(|b| {
                        (
                            b.label.clone(),
                            b.failure_probability_bound,
                            b.grinding_bits,
                        )
                    })
                    .collect();
                let expected: Vec<_> = plan
                    .blocks
                    .iter()
                    .map(|b| (format!("flock/{}", b.label), b.raw_error, b.bits))
                    .collect();
                assert_eq!(flock, expected, "{case}");
                assert!(security.compute_economic_security_bits() >= 100., "{case}");
            }
        }
    }
}

/// [`security_profiles_cover_both_targets_for_all_shapes`] for the bitz
/// opener at the 100-bit target, at every size its structured opening takes.
#[test]
fn bitz_security_profiles_cover_the_100_bit_target_for_all_shapes() {
    for circuit in EcdsaCircuit::ALL {
        for exponent in 3..=7 {
            for mode in [OuterMode::Split, OuterMode::AllRows] {
                let prepared = prepare_sha256_ecdsa_on(circuit, exponent, 100, mode).unwrap();
                assert!(prepared.bitz.is_some());
                let security = prepared.security().unwrap();
                assert!(security.compute_economic_security_bits() >= 100.);
                assert!(
                    security.compute_statistical_security_bits()
                        < security.compute_economic_security_bits()
                );
                assert!(security.blocks.iter().all(|b| b.grinding_bits <= 32));
            }
        }
    }
}
