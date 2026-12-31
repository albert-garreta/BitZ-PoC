//! Print the full proof sizes in docs/beep-prs.md, one JSON record per proof.
//! Use --save DIR to keep the proofs and --verify DIR for a separate replay.
#[allow(dead_code)]
#[path = "../benches/support/sha256_ecdsa_fixture.rs"]
mod shared_fixture;

use bincode::Options;
use bitz::{
    ligerito_flock::LigeritoSelection, piop::spartan::ecdsa_sha256::*, transcript::Blake3Transcript,
};
use clap::Parser;
use flock_core::pcs::commit::Commitment;
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared_fixture::{Curve, SignedFixture};
use std::{error::Error, fs, path::PathBuf};

#[derive(Parser)]
struct Args {
    /// Save a copy of each generated proof in a new directory.
    #[arg(long, conflicts_with = "verify")]
    save: Option<PathBuf>,
    /// Read and verify saved proofs instead of proving.
    #[arg(long)]
    verify: Option<PathBuf>,
    /// Also compare unique decoding at 128 bits, and alternate rates and folds at 32 compressions.
    #[arg(long)]
    all: bool,
}

// Same framing as benches/sha256_ecdsa_compare.rs, including the public commitment.
#[derive(Serialize, Deserialize)]
struct BitzWire {
    commitment: Commitment,
    proof: Vec<u8>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    if let Some(dir) = &args.save {
        fs::create_dir(dir)?;
    }
    for exp in 4..=7 {
        let fixture = SignedFixture::generate(Curve::P256, exp, 0)?;
        fixture.validate()?;
        // Leave five variables in the clear for all three profiles.
        let k = if exp <= 5 { 3 } else { 4 };
        for target in [100, 128] {
            compare(&args, &fixture, target, 3, k)?;
            if args.all && exp == 5 {
                for (rate, folds) in [(1, 3), (1, 4), (3, 4)] {
                    compare(&args, &fixture, target, rate, folds)?;
                }
            }
        }
    }
    Ok(())
}

fn compare(
    args: &Args,
    fixture: &SignedFixture,
    target: u32,
    log_inv_rate: usize,
    initial_k: usize,
) -> Result<(), Box<dyn Error>> {
    let exp = fixture.log_compressions;
    let statement = Sha256EcdsaStatement {
        log_compressions: exp,
        qx: fixture.qx,
        qy: fixture.qy,
        r: fixture.r,
        s: fixture.s,
    };
    let plain = if target == 100 { "custom" } else { "ext" };
    let mut profiles = vec![plain, "beep", "beep-prs"];
    if args.all && target == 128 {
        profiles.push("udrg");
    }
    let prepare = |profile: &str| -> Result<_, Box<dyn Error>> {
        let name = format!("{profile}:{log_inv_rate}:{initial_k}");
        let selection = LigeritoSelection::parse(&name, target as usize)?;
        Ok(prepare_sha256_ecdsa(exp.into(), target, OuterMode::Split)?.with_ligerito(selection)?)
    };
    for profile in profiles {
        let prepared = prepare(profile)?;
        let security = prepared.security()?;
        let bits = security.compute_economic_security_bits();
        assert!(bits + 1e-8 >= target as f64);
        let config = prepared.ligerito_configuration();
        let cfg = config.security();
        assert_eq!(cfg.target_security_bits, target as usize);
        assert_eq!(config.beep(), profile.starts_with("beep"));
        assert_eq!(config.prover().projected_rs, profile == "beep-prs");
        assert_eq!(config.verifier().projected_rs, profile == "beep-prs");
        let compressions = prepared.compressions();
        let filename =
            format!("p256-{compressions}-{target}-{profile}-{log_inv_rate}-{initial_k}.bin");
        let options = bincode::DefaultOptions::new().with_fixint_encoding();
        let bytes = if let Some(dir) = &args.verify {
            fs::read(dir.join(&filename))?
        } else {
            let witness = generate_sha256_ecdsa_witness(&prepared, &statement, &fixture.message)?;
            let hint = commit_sha256_ecdsa(&prepared, &witness)?;
            let proof = prove_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                &prepared,
                &statement,
                &witness,
                &hint,
                4,
            )?;
            options.serialize(&BitzWire {
                commitment: hint.commitment.clone(),
                proof: proof.to_bytes(),
            })?
        };
        let decoded: BitzWire = options
            .with_limit(bytes.len() as u64)
            .reject_trailing_bytes()
            .deserialize(&bytes)?;
        let proof = Sha256EcdsaProof::from_bytes(&decoded.proof)?;
        assert_eq!(proof.to_bytes(), decoded.proof);
        let verify = |relation| {
            verify_sha256_ecdsa(
                &mut Blake3Transcript::new(),
                relation,
                &statement,
                &decoded.commitment,
                &proof,
            )
        };
        verify(&prepared)?;
        if config.beep() {
            let other = if profile == "beep" {
                "beep-prs"
            } else {
                "beep"
            };
            assert!(verify(&prepare(other)?).is_err());
        }
        if let Some(dir) = &args.save {
            fs::write(dir.join(&filename), &bytes)?;
        }
        let row = json!({
            "compressions": compressions, "fixture": fixture.id, "target": target,
            "profile": config.selection().name(), "field": cfg.field,
            "folds": cfg.levels.iter().map(|l| l.k_recursive).collect::<Vec<_>>(),
            "queries": cfg.levels.iter().map(|l| l.queries).collect::<Vec<_>>(),
            "economic": bits, "statistical": security.compute_statistical_security_bits(),
            "wire_bytes": bytes.len(), "object_bytes": decoded.proof.len(),
            "wire_blake3": blake3::hash(&bytes).to_hex().to_string(),
        });
        println!("{row}");
    }
    Ok(())
}
