//! One method/configuration per process; fixture construction is outside timers.
mod common;
#[path = "support/sha256_ecdsa_fixture.rs"]
mod shared_fixture;

use bincode::Options;
use bitz::{piop::spartan::ecdsa_sha256::*, transcript::Blake3Transcript};
use flock_core::pcs::commit::Commitment;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::error::Error;
use std::{cell::RefCell, collections::HashMap, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Timing {
    Spans,
    WallClock,
}

#[derive(clap::Parser)]
#[command(args_override_self = true)]
struct Args {
    #[command(flatten)]
    cargo: common::cli::CargoArgs,
    #[arg(long, value_parser = ["bitz-split", "bitz-all", "spartan-mc", "binius64", "binius64-ligerito"])]
    method: String,
    /// The curve of the statement: `p256` runs the paper's P-256 circuit,
    /// `secp256k1` the circuit matched to Binius64's verifier.
    #[arg(long, default_value = "p256", value_parser = ["p256", "secp256k1"])]
    curve: String,
    #[arg(long)]
    r: usize,
    #[arg(long)]
    c: usize,
    #[arg(long, default_value = "100", value_parser = common::cli::ecdsa_target)]
    target: u32,
    #[arg(long, default_value = "1", value_parser = common::cli::positive)]
    threads: usize,
    #[arg(long, default_value = "3", value_parser = common::cli::positive)]
    reps: usize,
    #[arg(long, default_value = "0")]
    seed: u64,
    #[arg(long)]
    fixture: Option<std::path::PathBuf>,
    #[arg(long)]
    export_fixture: Option<std::path::PathBuf>,
    #[arg(long)]
    binius64_worker: Option<std::path::PathBuf>,
    #[arg(long = "log-inv-rate", alias = "binius-log-inv-rate", default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=3))]
    log_inv_rate: u8,
    /// Span timings by default; wall-clock omits internal phase breakdowns.
    #[arg(long, value_enum, default_value = "spans")]
    timing: Timing,
}

impl Args {
    fn exponent(&self) -> usize {
        self.r + self.c
    }
    fn curve(&self) -> shared_fixture::Curve {
        shared_fixture::Curve::parse(&self.curve).expect("validated by clap")
    }
    fn circuit(&self) -> EcdsaCircuit {
        EcdsaCircuit::for_curve_token(&self.curve).expect("every curve has one BitZ circuit")
    }
}

type Fixture = shared_fixture::SignedFixture;

fn fixture(args: &Args) -> Result<Fixture> {
    let fixture = match &args.fixture {
        Some(path) => Fixture::read(path)?,
        None => Fixture::generate(args.curve(), args.exponent() as u8, args.seed)?,
    };
    if fixture.log_compressions as usize != args.exponent()
        || fixture.seed != args.seed
        || fixture.curve != args.curve()
    {
        return Err("fixture configuration mismatch".into());
    }
    Ok(fixture)
}

fn statement(fixture: &Fixture) -> Sha256EcdsaStatement {
    Sha256EcdsaStatement {
        log_compressions: fixture.log_compressions,
        qx: fixture.qx,
        qy: fixture.qy,
        r: fixture.r,
        s: fixture.s,
    }
}

fn dispatch_binius(args: &Args) -> Result<()> {
    let worker = args
        .binius64_worker
        .as_ref()
        .ok_or("binius64 requires --binius64-worker PATH")?;
    let mut command = std::process::Command::new(worker);
    command.args([
        "--method",
        &args.method,
        "--curve",
        &args.curve,
        "--r",
        &args.r.to_string(),
        "--c",
        &args.c.to_string(),
        "--target",
        &args.target.to_string(),
        "--log-inv-rate",
        &args.log_inv_rate.to_string(),
        "--threads",
        &args.threads.to_string(),
        "--reps",
        &args.reps.to_string(),
        "--seed",
        &args.seed.to_string(),
    ]);
    if let Some(path) = &args.fixture {
        command.arg("--fixture").arg(path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        std::process::exit(command.status()?.code().unwrap_or(1));
    }
}

fn setup<T, E: Into<Box<dyn Error>>>(
    timing: Timing,
    f: impl FnOnce() -> std::result::Result<T, E>,
) -> Result<(T, f64)> {
    if timing == Timing::WallClock {
        let start = Instant::now();
        let value = f();
        let ms = start.elapsed().as_secs_f64() * 1000.;
        return Ok((value.map_err(Into::into)?, ms));
    }
    let (value, duration) =
        bitz::observability::measure(tracing::info_span!("benchmark:setup"), f)?;
    Ok((value.map_err(Into::into)?, duration.as_secs_f64() * 1000.))
}

/// Both backends use the same operation boundaries. Span timing captures
/// nested protocol phases; wall-clock measurements stay in this harness.
struct TrialTiming {
    recording: Option<bitz::observability::Recording>,
    wall_ms: RefCell<HashMap<&'static str, f64>>,
}

impl TrialTiming {
    fn start(timing: Timing) -> Result<Self> {
        Ok(Self {
            recording: if timing == Timing::Spans {
                Some(bitz::observability::Recording::start()?)
            } else {
                None
            },
            wall_ms: RefCell::new(HashMap::new()),
        })
    }

    fn enter(&self, name: &'static str, span: tracing::Span) -> TimedScope<'_> {
        TimedScope {
            timer: self,
            name,
            _span: span.entered(),
            start: self.recording.is_none().then(Instant::now),
        }
    }

    fn finish(self) -> Result<TrialMeasurements> {
        Ok(TrialMeasurements {
            intervals: self.recording.map(|r| r.intervals()).transpose()?,
            wall_ms: self.wall_ms.into_inner(),
        })
    }
}

struct TimedScope<'a> {
    timer: &'a TrialTiming,
    name: &'static str,
    _span: tracing::span::EnteredSpan,
    start: Option<Instant>,
}

impl TimedScope<'_> {
    fn in_scope<T>(self, f: impl FnOnce() -> T) -> T {
        f()
    }
}

impl Drop for TimedScope<'_> {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            let ms = start.elapsed().as_secs_f64() * 1000.;
            self.timer.wall_ms.borrow_mut().insert(self.name, ms);
        }
    }
}

struct TrialMeasurements {
    intervals: Option<Vec<bitz::observability::Interval>>,
    wall_ms: HashMap<&'static str, f64>,
}

impl TrialMeasurements {
    fn ms(&self, name: &str) -> f64 {
        match &self.intervals {
            Some(intervals) => common::span_ms(intervals, name),
            None => self.wall_ms[name],
        }
    }

    fn phases(&self, name: &str) -> Result<Vec<(String, f64)>> {
        match &self.intervals {
            Some(intervals) => Ok(bitz::observability::phase_totals(intervals, name)?),
            None => Ok(Vec::new()),
        }
    }
}

macro_rules! timed {
    ($timer:expr, $name:literal) => {
        $timer.enter($name, tracing::info_span!($name))
    };
}

#[derive(Serialize, Deserialize)]
struct BitzWire {
    commitment: Commitment,
    proof: Vec<u8>,
}

fn spartan_revision() -> Option<&'static str> {
    let package = include_str!("../Cargo.lock")
        .split("[[package]]")
        .find(|p| p.lines().any(|line| line == "name = \"spartan2\""))?;
    package
        .lines()
        .find_map(|l| l.strip_prefix("source = \"git+"))?
        .trim_end_matches('"')
        .rsplit_once('#')
        .map(|(_, rev)| rev)
}

#[derive(Serialize)]
struct Measurements<D> {
    setup_ms: f64,
    witness_ms: f64,
    commit_ms: f64,
    e2e_prover_ms: f64,
    protocol_ms: f64,
    verify_ms: f64,
    codec_ms: f64,
    proof_object_bytes: usize,
    proof_material_bytes: usize,
    outer_ms: Option<f64>,
    inner_ms: Option<f64>,
    opening_ms: Option<f64>,
    folding_ms: Option<f64>,
    #[serde(flatten)]
    details: D,
}

#[derive(Serialize)]
struct BitzDetails {
    proof_digest: String,
    prover_transcript: String,
    verifier_transcript: String,
    ligerito_profile: String,
    phases_seconds: Vec<(String, f64)>,
    verify_phases_seconds: Vec<(String, f64)>,
    /// The warm-up proof's encoded length by part (`Sha256EcdsaProof::size_breakdown`).
    #[serde(skip_serializing_if = "Option::is_none")]
    size_parts: Option<Vec<(String, usize)>>,
    /// Round 1's grinding nonce under a reduced modulus (Strategy 2): the
    /// smallest valid nonce, so the search hashed `nonce + 1` candidates.
    #[serde(skip_serializing_if = "Option::is_none")]
    round1_nonce: Option<u64>,
    /// The opening's proof-of-work searches while proving
    /// (`bitz::take_grind_clock`): milliseconds, candidates hashed and
    /// searches, for the native schedule and the Ligerito challenges.
    #[serde(skip_serializing_if = "Option::is_none")]
    grind_clock: Option<Value>,
    security: Value,
    circuit: Value,
}

#[derive(Serialize)]
struct SpartanDetails<P> {
    phases_ms: P,
    security: Value,
    circuit: Value,
}

#[derive(Serialize)]
struct SpartanPhases {
    matrix_ms: f64,
    folding_ms: f64,
    outer_ms: f64,
    inner_ms: f64,
    opening_ms: f64,
}

impl SpartanPhases {
    fn from_intervals(
        intervals: &[bitz::observability::Interval],
        folding: bool,
    ) -> std::io::Result<Self> {
        let millis = |label| {
            bitz::observability::duration(intervals, label).map(|d| d.as_secs_f64() * 1000.0)
        };
        let folding_ms = millis("spartan2.folding")?;
        Ok(Self {
            matrix_ms: millis("spartan2.matrix")?,
            // A single-step proof has a preparation span but no folding rounds.
            // Keep the existing JSON representation for that case.
            folding_ms: if folding { folding_ms } else { 0.0 },
            outer_ms: millis("spartan2.outer")?,
            inner_ms: millis("spartan2.inner")?,
            opening_ms: millis("spartan2.opening")?,
        })
    }
}

#[derive(Serialize)]
struct ResultRecord<'a, D> {
    schema: &'static str,
    timing: Timing,
    method: &'a str,
    /// Concrete opening provenance for benchmark artifacts.
    opener: &'a str,
    /// The projection modulus is split ([`bitz::piop::spartan::ecdsa_sha256`]'s
    /// `with_split_modulus`): `q ∈ [2^125, 2^126)`, row weights in halves.
    split_modulus: bool,
    /// Strategy 2 (`with_reduced_modulus`): `q_1 ∈ [2^125, 2^126)` for the
    /// PIOP, Round 1 re-projects the claim to `q_2` below the opening's
    /// no-wrap bound, one batch of grand products.
    reduce_modulus: bool,
    /// The statement's curve and the exact verifier circuit this row ran,
    /// so no two rows are compared without the runner checking both.
    curve: &'a str,
    circuit_profile: &'a str,
    zk: bool,
    fixture_profile: &'a str,
    trial: &'static str,
    sample: usize,
    log_compressions: usize,
    compressions: usize,
    message_bytes: usize,
    signatures: usize,
    r: Option<usize>,
    c: Option<usize>,
    security_target: Option<u32>,
    threads: usize,
    seed: u64,
    fixture_id: &'a str,
    statement_bytes: usize,
    statement: &'static str,
    spartan_revision: Option<&'static str>,
    verified: bool,
    prove_ms: f64,
    witness_to_proof_ms: f64,
    #[serde(flatten)]
    measurements: Measurements<D>,
}

fn result_record<'a, D>(
    args: &'a Args,
    fixture: &'a Fixture,
    circuit_profile: &'a str,
    trial: usize,
    row: Measurements<D>,
) -> ResultRecord<'a, D> {
    ResultRecord {
        schema: "bitz/sha256-ecdsa-compare/v1",
        timing: args.timing,
        method: &args.method,
        opener: OPENER.get().copied().unwrap_or("bitz"),
        split_modulus: SPLIT_MODULUS.get().copied().unwrap_or(false),
        reduce_modulus: REDUCE_MODULUS.get().copied().unwrap_or(false),
        curve: &args.curve,
        circuit_profile,
        zk: false,
        fixture_profile: &fixture.schema,
        trial: if trial == 0 { "warmup" } else { "sample" },
        sample: trial,
        log_compressions: args.exponent(),
        compressions: 1usize << args.exponent(),
        message_bytes: fixture.message.len(),
        signatures: 1,
        r: (args.method == "spartan-mc").then_some(args.r),
        c: (args.method == "spartan-mc").then_some(args.c),
        security_target: (args.method != "spartan-mc").then_some(args.target),
        threads: args.threads,
        seed: args.seed,
        fixture_id: &fixture.id,
        statement_bytes: 129,
        statement: "public-key-signature; witness-message",
        spartan_revision: spartan_revision(),
        verified: true,
        prove_ms: row.commit_ms + row.protocol_ms,
        witness_to_proof_ms: row.witness_ms + row.commit_ms + row.protocol_ms,
        measurements: row,
    }
}

fn emit<D: Serialize>(
    args: &Args,
    fixture: &Fixture,
    circuit_profile: &str,
    trial: usize,
    row: Measurements<D>,
) {
    println!(
        "{}",
        serde_json::to_string(&result_record(args, fixture, circuit_profile, trial, row))
            .expect("serialize SHA/ECDSA result")
    );
}

/// The Spartan2 adapter's native P-256 circuit (Bellpepper SHA chunks and a
/// T256 R1CS verifier); it exists for P-256 only.
const SPARTAN_CIRCUIT_PROFILE: &str = "sha256-chain-p256/spartan2-t256/v1";
/// The opener recorded on result rows: `bitz-log` once a dense claim was
/// opened with BitZ logarithmic.
static OPENER: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
/// Whether the run's relation drew a split modulus (`BITZ_ECDSA_MODULUS=split`).
static SPLIT_MODULUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
/// Whether the run's relation reduced its modulus in Round 1
/// (`BITZ_ECDSA_MODULUS=reduce`).
static REDUCE_MODULUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// The logarithmic opening's knobs: fold-bit ladder, recursive split, claim
/// rows, fold commitment floor.
type LogKnobs = (bitz::bitz::logarithmic::MuLadder, Option<usize>, Option<usize>, Option<usize>);

/// `BITZ_ECDSA_OPENER=log` opens the dense claim (2^8 compressions and up)
/// with BitZ logarithmic in one merged Ligerito run; `BITZ_ECDSA_LOG_MU`
/// sets the fold bits' ladder (default `lad:5:3:3:7`), `BITZ_ECDSA_LOG_A`
/// the recursive split, `BITZ_ECDSA_LOG_T` the claim grid's rows and
/// `BITZ_ECDSA_LOG_MIN` the fold commitment's floor. Unset or `bitz`: the
/// folds.
fn log_opening(target: usize) -> Result<Option<LogKnobs>> {
    match std::env::var("BITZ_ECDSA_OPENER").as_deref() {
        Err(_) | Ok("bitz") | Ok("structured") => Ok(None),
        Ok("log") | Ok("structured-log") => {
            let request =
                std::env::var("BITZ_ECDSA_LOG_MU").unwrap_or_else(|_| "lad:5:3:3:7".into());
            let ladder = bitz::bitz::logarithmic::MuLadder::parse(&request, target)
                .map_err(|e| format!("BITZ_ECDSA_LOG_MU={request}: {e}"))?;
            let knob = |name: &str| -> Result<Option<usize>> {
                match std::env::var(name) {
                    Ok(value) => Ok(Some(value.parse::<usize>().map_err(|e| format!("{name}={value}: {e}"))?)),
                    Err(_) => Ok(None),
                }
            };
            Ok(Some((ladder, knob("BITZ_ECDSA_LOG_A")?, knob("BITZ_ECDSA_LOG_T")?, knob("BITZ_ECDSA_LOG_MIN")?)))
        }
        Ok(other) => Err(format!(
            "BITZ_ECDSA_OPENER={other}: expected bitz, log, structured or structured-log"
        )
        .into()),
    }
}

fn bitz(args: &Args, fixture: &Fixture, mode: OuterMode) -> Result<()> {
    let statement = statement(fixture);
    // The campaign runner selects the opener rate per case through
    // `BITZ_LIG_PROFILE`; record the request verbatim on every row.
    let ligerito_profile =
        std::env::var("BITZ_LIG_PROFILE").unwrap_or_else(|_| "default-by-target".into());
    let circuit = args.circuit();
    let log = log_opening(args.target as usize)?;
    // `BITZ_ECDSA_OPENER=structured` (or `structured-log`): the structured
    // opening past 2^7 compressions (the relation's default there is the
    // dense one), with BitZ logarithmic for `structured-log`.
    let structured = matches!(
        std::env::var("BITZ_ECDSA_OPENER").as_deref(),
        Ok("structured") | Ok("structured-log")
    );
    let (prepared, setup_ms) = setup(args.timing, || {
        prepare_sha256_ecdsa_on(circuit, args.exponent(), args.target, mode)
            .and_then(|p| p.with_ligerito(common::ligerito_selection(args.target as usize)))
            .and_then(|p| {
                // Every opening knob applies past 2^7 compressions only (the
                // 2^7 row stays the paper's structured opening).
                if !p.uses_dense_opening() {
                    return Ok(p);
                }
                let mut label = "bitz";
                let p = if structured {
                    label = "bitz-structured";
                    let p = p.with_structured_opening()?;
                    // `BITZ_ECDSA_STRUCTURED_T`: the structured grids' rows.
                    match std::env::var("BITZ_ECDSA_STRUCTURED_T") {
                        Ok(rows) => p.with_structured_rows(rows.parse().map_err(|e| {
                            Sha256EcdsaError(format!("BITZ_ECDSA_STRUCTURED_T={rows}: {e}"))
                        })?)?,
                        Err(_) => p,
                    }
                } else {
                    p
                };
                // `BITZ_ECDSA_DENSE_T`: the dense opening's claim rows (plain folds).
                let p = match std::env::var("BITZ_ECDSA_DENSE_T") {
                    Ok(rows) if !structured && log.is_none() => {
                        label = "bitz";
                        p.with_dense_claim_rows(rows.parse().map_err(|e| Sha256EcdsaError(format!("BITZ_ECDSA_DENSE_T={rows}: {e}")))?)?
                    }
                    _ => p,
                };
                let p = match log {
                    Some((ladder, a, rows, floor)) => {
                        label = if structured { "bitz-structured-log" } else { "bitz-log" };
                        let p = match rows {
                            Some(rows) if !structured => p.with_dense_claim_rows(rows)?,
                            _ => p,
                        };
                        let p = p.with_log_opening(ladder, a)?;
                        match floor {
                            Some(floor) => p.with_log_floor(floor)?,
                            None => p,
                        }
                    }
                    None => p,
                };
                let _ = OPENER.set(label);
                Ok(p)
            })
            // `BITZ_ECDSA_MODULUS=split`: the projection modulus from
            // `[2^125, 2^126)`, the opening's row weights in halves (every size).
            .and_then(|p| {
                let p = match std::env::var("BITZ_ECDSA_MODULUS").as_deref() {
                    Ok("split") => p.with_split_modulus()?,
                    Ok("reduce") => p.with_reduced_modulus()?,
                    Ok("default") | Err(_) => p,
                    Ok(other) => {
                        return Err(Sha256EcdsaError(format!(
                            "BITZ_ECDSA_MODULUS={other}: expected split, reduce or default"
                        )));
                    }
                };
                let _ = SPLIT_MODULUS.set(p.split_modulus());
                let _ = REDUCE_MODULUS.set(p.reduce_modulus());
                Ok(p)
            })
    })?;

    let security = prepared.security()?;
    for trial in 0..=args.reps {
        let recording = TrialTiming::start(args.timing)?;
        let e2e = timed!(recording, "benchmark:e2e");
        let witness = timed!(recording, "benchmark:witness")
            .in_scope(|| generate_sha256_ecdsa_witness(&prepared, &statement, &fixture.message))?;
        let hint = timed!(recording, "benchmark:commit")
            .in_scope(|| commit_sha256_ecdsa(&prepared, &witness))?;
        let mut prover_transcript = Blake3Transcript::new();
        // The warm-up proof records the prover's size marks (a few per
        // proof) for its size breakdown; the timed samples record none.
        bitz::bitz::record_size_marks(trial == 0);
        let _ = bitz::bitz::take_grind_clock();
        let proof = timed!(recording, "benchmark:protocol").in_scope(|| {
            prove_sha256_ecdsa(
                &mut prover_transcript,
                &prepared,
                &statement,
                &witness,
                &hint,
                4,
            )
        })?;
        let size_marks = bitz::bitz::take_size_marks();
        bitz::bitz::record_size_marks(false);
        let [native_grind, flock_grind, _] = bitz::bitz::take_grind_clock();
        let grind_clock = json!({
            "native_ms": native_grind.nanos as f64 / 1e6, "native_hashes": native_grind.hashes, "native_searches": native_grind.searches,
            "flock_ms": flock_grind.nanos as f64 / 1e6, "flock_hashes": flock_grind.hashes, "flock_searches": flock_grind.searches,
        });
        drop(e2e);
        let codec = timed!(recording, "benchmark:codec");
        let proof_bytes = proof.to_bytes();
        let object_bytes = proof_bytes.len();
        let proof_digest = blake3::hash(&proof_bytes).to_hex().to_string();
        let wire = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(&BitzWire {
                commitment: hint.commitment.clone(),
                proof: proof_bytes,
            })?;
        let decoded: BitzWire = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(wire.len() as u64)
            .reject_trailing_bytes()
            .deserialize(&wire)?;
        let decoded_proof = Sha256EcdsaProof::from_bytes(&decoded.proof)?;
        drop(codec);
        let mut verifier_transcript = Blake3Transcript::new();
        timed!(recording, "benchmark:verification").in_scope(|| {
            fixture.validate_statement()?;
            verify_sha256_ecdsa(
                &mut verifier_transcript,
                &prepared,
                &statement,
                &decoded.commitment,
                &decoded_proof,
            )
            .map_err(|e| -> Box<dyn Error> { e.into() })
        })?;
        let timings = recording.finish()?;
        let size_parts = if trial == 0 {
            let parts = proof
                .size_breakdown(prepared.ligerito_configuration().extension(), &size_marks)
                .ok_or("proof size breakdown: marks or Ligerito proof do not parse")?;
            let accounted: usize = parts.iter().map(|(_, bytes)| bytes).sum();
            if accounted != object_bytes {
                return Err(format!("proof size breakdown: {accounted} of {object_bytes} bytes").into());
            }
            Some(parts)
        } else {
            None
        };
        let witness_ms = timings.ms("benchmark:witness");
        let commit_ms = timings.ms("benchmark:commit");
        let protocol_ms = timings.ms("benchmark:protocol");
        let e2e_prover_ms = timings.ms("benchmark:e2e");
        let codec_ms = timings.ms("benchmark:codec");
        let verify_ms = timings.ms("benchmark:verification");
        let phases = timings.phases("benchmark:e2e")?;
        let verify_phases = timings.phases("benchmark:verification")?;
        let phase = |name: &str| {
            phases
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value * 1000.)
        };
        emit(
            args,
            fixture,
            circuit.profile(),
            trial,
            Measurements {
                setup_ms,
                witness_ms,
                commit_ms,
                e2e_prover_ms,
                protocol_ms,
                verify_ms,
                codec_ms,
                proof_object_bytes: object_bytes,
                proof_material_bytes: wire.len(),
                outer_ms: phase("ecdsa:outer_prove"),
                inner_ms: phase("ecdsa:shared_inner_prove"),
                // The terminal BitZ opening.
                opening_ms: phase("ecdsa:bitz_prove"),
                folding_ms: None,
                details: BitzDetails {
                    proof_digest,
                    prover_transcript: blake3::Hash::from(prover_transcript.state_digest())
                        .to_hex()
                        .to_string(),
                    verifier_transcript: blake3::Hash::from(verifier_transcript.state_digest())
                        .to_hex()
                        .to_string(),
                    ligerito_profile: ligerito_profile.clone(),
                    phases_seconds: phases,
                    verify_phases_seconds: verify_phases,
                    size_parts,
                    round1_nonce: proof.round1_nonce(),
                    grind_clock: Some(grind_clock),
                    security: json!({"model": "round-by-round-economic", "economic_bits": security.compute_economic_security_bits(),
                    "statistical_bits_lower_bound": security.compute_statistical_security_bits(), "projection_bits": prepared.projection_bits(),
                    // Each challenge block: raw soundness bits, proof-of-work bits (rounded up to whole bits, then as
                    // executed: Round 1's prime draw asks for a fraction), occurrences per proof.
                    "blocks": security.blocks.iter().map(|b| json!({"label": b.label, "raw_bits": -b.failure_probability_bound.log2(),
                        "grinding_bits": b.grinding_bits, "difficulty_bits": b.difficulty.bits(),
                        "occurrences": b.max_occurrences})).collect::<Vec<_>>(),
                    "ligerito": common::ligerito_report(prepared.ligerito_configuration(), prepared.ligerito_configuration().round0(args.target)?) }),
                    circuit: json!({"profile": circuit.profile(), "curve": circuit.curve().name,
                    "verifier_witness_bits": circuit.witness_bits(), "verifier_rows": circuit.r1cs_rows(),
                    "nonlinear_rows": prepared.nonlinear_rows(), "linear_rows": prepared.linear_rows(),
                    "outer_active_rows": prepared.outer_rows(), "outer_slots": prepared.outer_domain_size(),
                    "source_bits": prepared.live_source_bits(), "assignment_bits": prepared.live_assignment_bits()}),
                },
            },
        );
    }
    Ok(())
}

fn spartan(args: &Args, fixture: &Fixture) -> Result<()> {
    use spartan2::sha256_ecdsa::{Prepared, Proof, Statement};
    let s = fixture;
    let statement = Statement {
        log_compressions: s.log_compressions,
        qx: s.qx,
        qy: s.qy,
        r: s.r,
        s: s.s,
    };
    let (prepared, setup_ms) = setup(args.timing, || Prepared::setup(args.r, args.c))?;
    for trial in 0..=args.reps {
        let recording = TrialTiming::start(args.timing)?;
        let e2e = timed!(recording, "benchmark:e2e");
        let witness = timed!(recording, "benchmark:witness")
            .in_scope(|| prepared.generate_witness(&statement, &fixture.message))?;
        let committed =
            timed!(recording, "benchmark:commit").in_scope(|| prepared.commit(witness))?;
        let proof = timed!(recording, "benchmark:protocol")
            .in_scope(|| prepared.prove(&statement, &committed))?;
        drop(e2e);
        let codec = timed!(recording, "benchmark:codec");
        let bytes = proof.to_bytes()?;
        let decoded = Proof::from_bytes(&bytes)?;
        drop(codec);
        timed!(recording, "benchmark:verification").in_scope(|| -> Result<()> {
            fixture.validate_statement()?;
            prepared.verify(&statement, &decoded)?;
            Ok(())
        })?;
        let timings = recording.finish()?;
        let phases = timings
            .intervals
            .as_ref()
            .map(|intervals| SpartanPhases::from_intervals(intervals, args.c != 0))
            .transpose()?;
        let witness_ms = timings.ms("benchmark:witness");
        let commit_ms = timings.ms("benchmark:commit");
        let protocol_ms = timings.ms("benchmark:protocol");
        let e2e_prover_ms = timings.ms("benchmark:e2e");
        let codec_ms = timings.ms("benchmark:codec");
        let verify_ms = timings.ms("benchmark:verification");
        emit(
            args,
            fixture,
            SPARTAN_CIRCUIT_PROFILE,
            trial,
            Measurements {
                setup_ms,
                witness_ms,
                commit_ms,
                e2e_prover_ms,
                protocol_ms,
                verify_ms,
                codec_ms,
                proof_object_bytes: bytes.len(),
                proof_material_bytes: bytes.len(),
                outer_ms: phases.as_ref().map(|p| p.outer_ms),
                inner_ms: phases.as_ref().map(|p| p.inner_ms),
                opening_ms: phases.as_ref().map(|p| p.opening_ms),
                folding_ms: if args.c == 0 {
                    None
                } else {
                    phases.as_ref().map(|p| p.folding_ms)
                },
                details: SpartanDetails {
                    phases_ms: phases,
                    circuit: json!({"sha": prepared.sizes()[0], "p256": prepared.sizes()[1]}),
                    security: json!({"model": "discrete-log-and-fiat-shamir", "group": "T256", "constraint_field": "P256-Fp",
                    "transcript": "Keccak256", "pcs": "Hyrax-direct", "hyrax_columns": 2048,
                    "nominal_group_security_bits": 128, "statistical_bits_lower_bound": null}),
                },
            },
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = <Args as clap::Parser>::parse();
    let exponent = args.r.checked_add(args.c).ok_or("exponent overflow")?;
    if !(3..=16).contains(&exponent) {
        return Err("require 3 <= r+c <= 16 and target 100/128".into());
    }
    if args.method == "binius64-ligerito" && args.target != 100 {
        return Err("the BitZ opener gate is fixed at 100 bits".into());
    }
    if args.method == "spartan-mc" && args.curve != "p256" {
        return Err("spartan-mc has a P-256 circuit only".into());
    }
    if let Some(path) = &args.export_fixture {
        return shared_fixture::SignedFixture::generate(
            args.curve(),
            args.exponent() as u8,
            args.seed,
        )?
        .write(path);
    }
    if args.method.starts_with("binius64") {
        if args.timing == Timing::WallClock {
            return Err("--timing wall-clock supports bitz-split, bitz-all and spartan-mc".into());
        }
        return dispatch_binius(&args);
    }
    if args.timing == Timing::Spans {
        bitz::observability::install()?;
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(args.threads)
        .build_global()?;

    let fixture = fixture(&args)?;
    let result = match args.method.as_str() {
        "bitz-split" => bitz(&args, &fixture, OuterMode::Split),
        "bitz-all" => bitz(&args, &fixture, OuterMode::AllRows),
        "spartan-mc" => spartan(&args, &fixture),
        _ => unreachable!(),
    };
    result
}

#[cfg(test)]
mod reporting_tests {
    use super::*;

    #[test]
    fn spartan_phases_preserve_numeric_fields_and_single_step_folding_zero() {
        let intervals: Vec<_> = ["matrix", "folding", "outer", "inner", "opening"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| bitz::observability::Interval {
                id: i as u64,
                parent: None,
                track_id: 0,
                depth: 0,
                name: name.into(),
                component: Some(format!("spartan2.{name}")),
                start_ns: i as u64 * 10_000_000,
                end_ns: i as u64 * 10_000_000 + (i as u64 + 1) * 1_000_000,
            })
            .collect();
        for folding in [false, true] {
            let phases = SpartanPhases::from_intervals(&intervals, folding).unwrap();
            assert_eq!(
                serde_json::to_value(phases).unwrap(),
                json!({
                    "matrix_ms": 1.0, "folding_ms": if folding { 2.0 } else { 0.0 },
                    "outer_ms": 3.0, "inner_ms": 4.0, "opening_ms": 5.0,
                })
            );
        }
        assert!(SpartanPhases::from_intervals(&intervals[..4], true).is_err());
        let mut duplicate = intervals.clone();
        duplicate.push(intervals[0].clone());
        assert!(SpartanPhases::from_intervals(&duplicate, true).is_err());
    }

    #[test]
    fn result_envelope_keeps_totals_nulls_and_trial_numbering() {
        let mut args = Args {
            cargo: Default::default(),
            method: "bitz-split".into(),
            curve: "p256".into(),
            r: 1,
            c: 2,
            target: 100,
            threads: 1,
            reps: 1,
            seed: 0,
            fixture: None,
            export_fixture: None,
            binius64_worker: None,
            log_inv_rate: 1,
            timing: Timing::Spans,
        };
        let fixture = Fixture::generate(shared_fixture::Curve::P256, 3, 0).unwrap();
        let row = || Measurements {
            setup_ms: 1.0,
            witness_ms: 2.0,
            commit_ms: 3.0,
            e2e_prover_ms: 15.0,
            protocol_ms: 4.0,
            verify_ms: 5.0,
            codec_ms: 6.0,
            proof_object_bytes: 7,
            proof_material_bytes: 8,
            outer_ms: None,
            inner_ms: None,
            opening_ms: None,
            folding_ms: None,
            details: BitzDetails {
                proof_digest: "test-proof".into(),
                prover_transcript: "test-prover".into(),
                verifier_transcript: "test-verifier".into(),
                ligerito_profile: "custom:1:4".into(),
                phases_seconds: vec![("commit".into(), 0.003)],
                verify_phases_seconds: vec![],
                size_parts: None,
                round1_nonce: None,
                grind_clock: None,
                security: json!({"bits":100}),
                circuit: json!({}),
            },
        };
        let warmup =
            serde_json::to_value(result_record(&args, &fixture, "profile/v1", 0, row())).unwrap();
        assert_eq!(warmup["trial"], "warmup");
        assert_eq!(warmup["curve"], "p256");
        assert_eq!(warmup["circuit_profile"], "profile/v1");
        assert_eq!(warmup["fixture_profile"], shared_fixture::SCHEMA);
        assert_eq!(warmup["sample"], 0);
        assert_eq!(warmup["prove_ms"], 7.0);
        assert_eq!(warmup["witness_to_proof_ms"], 9.0);
        for key in ["r", "c", "outer_ms", "inner_ms", "opening_ms", "folding_ms"] {
            assert!(warmup.get(key).unwrap().is_null(), "{key}");
        }
        assert_eq!(warmup["phases_seconds"], json!([["commit", 0.003]]));
        assert!(warmup.get("phases_ms").is_none());
        assert!(warmup["proof_object_bytes"].is_u64());
        args.method = "spartan-mc".into();
        let sample =
            serde_json::to_value(result_record(&args, &fixture, "profile/v1", 1, row())).unwrap();
        assert_eq!(sample["trial"], "sample");
        assert_eq!(sample["sample"], 1);
        assert_eq!(sample["r"], 1);
        assert_eq!(sample["c"], 2);
        assert!(sample.get("security_target").unwrap().is_null());
    }
}

#[cfg(test)]
mod cli_tests {
    use super::Args;
    use clap::{CommandFactory, Parser, error::ErrorKind};

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(
            ["ecdsa", "--method", "bitz-split", "--r", "1", "--c", "2"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
    }

    #[test]
    fn defaults_script_options_and_last_value_wins() {
        Args::command().debug_assert();
        let defaults = parse(&["--bench"]).unwrap();
        assert_eq!(
            (
                defaults.exponent(),
                defaults.target,
                defaults.threads,
                defaults.reps,
                defaults.seed
            ),
            (3, 100, 1, 3, 0)
        );
        let args = parse(&[
            "--method",
            "spartan-mc",
            "--r",
            "14",
            "--c",
            "2",
            "--target",
            "128",
            "--threads",
            "8",
            "--reps",
            "5",
            "--seed",
            "42",
            "--fixture",
            "fixture.json",
            "--export-fixture",
            "export.json",
            "--binius64-worker",
            "worker",
        ])
        .unwrap();
        assert_eq!(
            (
                args.method.as_str(),
                args.exponent(),
                args.target,
                args.threads,
                args.reps,
                args.seed
            ),
            ("spartan-mc", 16, 128, 8, 5, 42)
        );
        assert_eq!(
            args.fixture.as_deref(),
            Some(std::path::Path::new("fixture.json"))
        );
        assert_eq!(
            args.export_fixture.as_deref(),
            Some(std::path::Path::new("export.json"))
        );
        assert_eq!(
            args.binius64_worker.as_deref(),
            Some(std::path::Path::new("worker"))
        );
        for method in ["bitz-all", "binius64"] {
            assert_eq!(parse(&["--method", method]).unwrap().method, method);
        }
        assert_eq!(parse(&[]).unwrap().curve, "p256");
        assert_eq!(parse(&["--curve", "secp256k1"]).unwrap().curve, "secp256k1");
        assert!(parse(&["--curve", "secp256r1"]).is_err());
    }

    #[test]
    fn rejects_unknown_missing_and_invalid_scalar_options() {
        for value in ["100", "0100", "+100"] {
            assert_eq!(parse(&["--target", value]).unwrap().target, 100);
        }
        for extra in [
            &["--method", "unknown"][..],
            &["--target", "114"],
            &["--target", "129"],
            &["--threads", "0"],
            &["--reps", "0"],
            &["--r", "nope"],
            &["--seed", "-1"],
            &["--unknown"],
            &["--fixture"],
        ] {
            assert!(parse(extra).is_err(), "accepted {extra:?}");
        }
        for argv in [
            &["ecdsa"][..],
            &["ecdsa", "--method", "bitz-split", "--r", "1"],
        ] {
            assert!(Args::try_parse_from(argv).is_err());
        }
        assert_eq!(
            Args::try_parse_from(["ecdsa", "--help"])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::DisplayHelp
        );
    }
}
