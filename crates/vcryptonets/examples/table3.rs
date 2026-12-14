//! Proves the encrypted inference of the networks of the Verifiable
//! CryptoNets artifact (the rows of the paper's Table 3) and prints timings
//! and proof sizes.
//!
//! ```text
//! table3 <data root> <model | all> [--batch N] [--runs R] [--warmups W]
//!        [--target BITS] [--public] [--samples M] [--delta-in X] [--deltas X,Y,…]
//!        [--threads T] [--ligerito fast|udr|custom:R:K|…] [--commit-quotient]
//!        [--accuracy]
//! ```
//!
//! `<data root>` holds the artifact's `models/NAME.npz` and `data/SET.npz`
//! archives, each unpacked into a directory of its name. The model is
//! committed by default (as in the paper); `--public` leaves it in the
//! statement; `--commit-quotient` commits the quotient with BitZ instead of
//! sending it in the clear. Times are medians over `R` runs after `W` warm-ups in one
//! process; the first (cold) run is printed beside them. The prover's time
//! covers what the paper's does: from the evaluation trace to the proof
//! (packing and committing the witness, the quotient, the PIOP and the
//! openings); the encrypted evaluation, the keys and the model commitment
//! are outside. `--threads T` runs the prover and the verifier on a pool of
//! `T` threads (the evaluation keeps all of them). `--accuracy` also
//! evaluates the whole test set under encryption, batch after batch, and
//! prints the accuracy of the decrypted predictions (the paper's "Acc.").

use std::path::Path;
use std::time::Instant;

use bitz::piop::spartan::protocol::bitz_opener::BitZLigerito;

use vcryptonets::circuit::{Model, decrypt_outputs, encrypt_batch, evaluate};
use vcryptonets::ckks::Scheme;
use vcryptonets::network::Net;
use vcryptonets::params::{Sizing, choose, he_standard_log_q};
use vcryptonets::protocol::{Options as SetupOptions, Setup, Timings, prove, verify};

/// The scales of the paper's standard-rescale rows: `(log₂ Δ_in, log₂` of
/// the scale after the rescale`)`.
fn table_scales(name: &str) -> Option<(f64, Vec<f64>)> {
    Some(match name {
        "mnist-16" => (27.5, vec![17.0]),
        "mnist-32" => (25.75, vec![17.0]),
        "mnist-100" => (26.25, vec![17.0]),
        "cifar-128" => (25.0, vec![15.75]),
        "cifar-256" => (25.0, vec![15.75]),
        "cifar-512" => (23.0, vec![15.75]),
        _ => return None,
    })
}

struct Options {
    batch: Option<usize>,
    runs: usize,
    warmups: usize,
    target: usize,
    public: bool,
    samples: Option<usize>,
    delta_in: Option<f64>,
    deltas: Option<Vec<f64>>,
    threads: Option<usize>,
    ligerito: String,
    commit_quotient: bool,
    accuracy: bool,
}

/// The peak resident memory of this process, in bytes.
fn peak_rss() -> u64 {
    // `struct rusage`: two `timeval`s (16 bytes each on 64-bit Unix), then
    // `ru_maxrss` and thirteen more `long`s.
    #[repr(C)]
    struct Usage {
        times: [i64; 4],
        max_rss: i64,
        rest: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Usage) -> i32;
    }
    let mut usage = Usage { times: [0; 4], max_rss: 0, rest: [0; 13] };
    // SAFETY: `usage` is a valid, writable `struct rusage`; 0 is RUSAGE_SELF.
    if unsafe { getrusage(0, &mut usage) } != 0 {
        return 0;
    }
    // Bytes on macOS, kibibytes elsewhere.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    usage.max_rss.max(0) as u64 * unit
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    values[values.len() / 2]
}

fn run(root: &Path, name: &str, options: &Options) -> Result<(), String> {
    let clock = Instant::now();
    let net = Net::load(root, name)?;
    let shape: Vec<String> = net.layers.iter().map(|layer| layer.n_out.to_string()).collect();
    println!("== {name}: {} inputs -> {} ({} test inputs)", net.n_in(), shape.join(" -> "), net.samples());

    let samples = options.samples.unwrap_or(net.samples()).min(net.samples());
    let maxima = net.maxima(samples);
    let (delta_in, deltas) = match (options.delta_in, &options.deltas, table_scales(name)) {
        (Some(delta_in), Some(deltas), _) => (delta_in, deltas.clone()),
        (_, _, Some(scales)) => scales,
        _ => return Err(format!("no scales known for {name}: pass --delta-in and --deltas")),
    };
    let scales: Vec<f64> = net.layers.iter().map(|layer| layer.scale).collect();
    let params = choose(&Sizing::new(scales, maxima.clone(), delta_in, deltas)).map_err(|e| e.to_string())?;
    println!("{}", params.report());
    println!(
        "  wire maxima over {samples} inputs: {:?}",
        maxima.iter().map(|m| (m * 100.0).round() / 100.0).collect::<Vec<_>>()
    );
    if let Some(bound) = he_standard_log_q(params.n) {
        if params.log_q_top() > bound {
            println!("  WARNING: log q exceeds the 128-bit bound {bound}");
        }
    }

    let scheme = Scheme::keygen(params, 1);
    let model = Model::new(&net, &scheme.params);
    let batch_size = options.batch.unwrap_or(scheme.params.n / 2).min(scheme.params.n / 2).min(net.samples());
    let batch: Vec<usize> = (0..batch_size).collect();
    let inputs = encrypt_batch(&scheme, &net, &batch);
    println!("  loaded, keys and {} input ciphertexts in {:.2} s", inputs.gates, clock.elapsed().as_secs_f64());

    let clock = Instant::now();
    let trace = evaluate(&scheme, &model, inputs);
    println!("  encrypted evaluation: {:.2} s", clock.elapsed().as_secs_f64());

    if options.accuracy {
        // The whole test set, batch after batch of N/2.
        let (mut encrypted, mut plain) = (0usize, 0usize);
        for first in (0..net.samples()).step_by(scheme.params.n / 2) {
            let indices: Vec<usize> = (first..(first + scheme.params.n / 2).min(net.samples())).collect();
            let trace = evaluate(&scheme, &model, encrypt_batch(&scheme, &net, &indices));
            let decrypted = decrypt_outputs(&scheme, &trace, indices.len());
            for (slot, &k) in indices.iter().enumerate() {
                let got: Vec<f64> = decrypted.iter().map(|feature| feature[slot]).collect();
                let expected = net.forward(&net.input(k));
                encrypted += usize::from(Net::argmax(&got) == usize::from(net.y_test[k]));
                plain += usize::from(Net::argmax(expected.last().expect("layers")) == usize::from(net.y_test[k]));
            }
        }
        let percent = |count: usize| 100.0 * count as f64 / net.samples() as f64;
        println!(
            "  ACCURACY {name} over {} inputs: encrypted {:.2} %, plaintext {:.2} %",
            net.samples(),
            percent(encrypted),
            percent(plain)
        );
    }

    // The decrypted outputs against the plaintext network.
    let decrypted = decrypt_outputs(&scheme, &trace, batch_size);
    let (mut worst, mut agree, mut correct) = (0f64, 0usize, 0usize);
    for &k in &batch {
        let expected = net.forward(&net.input(k));
        let expected = expected.last().expect("layers");
        let got: Vec<f64> = decrypted.iter().map(|feature| feature[k]).collect();
        for (a, b) in got.iter().zip(expected) {
            worst = worst.max((a - b).abs());
        }
        agree += usize::from(Net::argmax(&got) == Net::argmax(expected));
        correct += usize::from(Net::argmax(&got) == usize::from(net.y_test[k]));
    }
    println!(
        "  decrypted vs plaintext over {batch_size} inputs: max |error| {worst:.4}, same class {agree}/{batch_size}, \
         accuracy {:.2} %",
        100.0 * correct as f64 / batch_size as f64
    );

    let clock = Instant::now();
    let ligerito = BitZLigerito::parse(&options.ligerito, options.target)?;
    let choices = SetupOptions {
        committed_model: !options.public,
        committed_quotient: options.commit_quotient,
        ligerito,
        target_bits: options.target,
    };
    let setup = Setup::with_options(&scheme.params, &model, &choices)?;
    let hint = if options.public { None } else { Some(setup.commit_model(&model)?) };
    let layout = &setup.layout;
    println!(
        "  witness: {} columns of {} bits in use (2^{} committed bits); setup{} {:.2} s",
        layout.used,
        scheme.params.n * 16,
        layout.log_rows + layout.log_columns,
        match &setup.weights {
            Some((weights, _)) => format!(
                " and model commitment (2^{} bits, {}-bit entries)",
                weights.log_rows + weights.log_columns,
                weights.entry_bits
            ),
            None => String::new(),
        },
        clock.elapsed().as_secs_f64()
    );

    let keys = &scheme.public;
    let commitment = hint.as_ref().map(|hint| &hint.commitment);
    let threads = options.threads.unwrap_or(rayon::current_num_threads());
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(|e| e.to_string())?;
    let (mut all, mut verifier_times) = (Vec::<Timings>::new(), Vec::new());
    let mut last = None;
    for index in 0..options.warmups + options.runs {
        let (proof, timings) = pool.install(|| prove(&setup, &model, keys, &trace, hint.as_ref()))?;
        let clock = Instant::now();
        pool.install(|| verify(&setup, keys, &trace.inputs, &trace.outputs, commitment, &proof))?;
        let verified = clock.elapsed().as_secs_f64();
        if index == 0 {
            println!("  cold run: prove {:.3} s, verify {:.3} s", timings.total, verified);
        }
        if index >= options.warmups {
            all.push(timings);
            verifier_times.push(verified);
        }
        last = Some(proof);
    }
    let proof = last.ok_or("no run")?;
    let pick = |f: &dyn Fn(&Timings) -> f64| median(&mut all.iter().map(f).collect::<Vec<_>>());
    let total = pick(&|t| t.total);
    println!(
        "  prove (median of {}): {total:.3} s = commit {:.3} + quotient {:.3} + hashing {:.3} + sumchecks {:.3} \
         + witness opening {:.3} + quotient opening {:.3} + model opening {:.3}",
        options.runs,
        pick(&|t| t.commit),
        pick(&|t| t.quotient),
        pick(&|t| t.hashing),
        pick(&|t| t.sumchecks),
        pick(&|t| t.witness_opening),
        pick(&|t| t.quotient_opening),
        pick(&|t| t.weights_opening),
    );
    let verifier = median(&mut verifier_times);
    let size = proof.size(&setup.hq);
    let kib = |bytes: usize| bytes as f64 / 1024.0;
    println!("  verify (median): {verifier:.3} s");
    println!(
        "  proof: {:.1} KiB = quotient {:.1} + PIOP {:.1} + witness opening {:.1} + model opening {:.1}",
        kib(size.total()),
        kib(size.quotient),
        kib(size.piop),
        kib(size.witness_opening),
        kib(size.weights_opening),
    );
    println!(
        "  RESULT {name} threads={threads} prove_s={total:.3} verify_s={verifier:.3} proof_kib={:.1} log_bits={} batch={batch_size} \
         ligerito={} quotient={} peak_rss_gib={:.2}",
        kib(size.total()),
        layout.log_rows + layout.log_columns,
        options.ligerito,
        if options.commit_quotient { "committed" } else { "clear" },
        peak_rss() as f64 / (1u64 << 30) as f64,
    );
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!(
            "usage: table3 <data root> <model | all> [--batch N] [--runs R] [--warmups W] [--target BITS] [--public] [--samples M] [--delta-in X] [--deltas X,Y]"
        );
        std::process::exit(2);
    }
    let mut options = Options {
        batch: None,
        runs: 5,
        warmups: 2,
        target: 100,
        public: false,
        samples: None,
        delta_in: None,
        deltas: None,
        threads: None,
        ligerito: "fast".to_owned(),
        commit_quotient: false,
        accuracy: false,
    };
    let mut rest = args[2..].iter();
    while let Some(flag) = rest.next() {
        let mut value = || rest.next().cloned().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--batch" => options.batch = Some(value().parse().expect("a number")),
            "--runs" => options.runs = value().parse().expect("a number"),
            "--warmups" => options.warmups = value().parse().expect("a number"),
            "--target" => options.target = value().parse().expect("a number"),
            "--samples" => options.samples = Some(value().parse().expect("a number")),
            "--delta-in" => options.delta_in = Some(value().parse().expect("a number")),
            "--deltas" => options.deltas = Some(value().split(',').map(|x| x.parse().expect("a number")).collect()),
            "--threads" => options.threads = Some(value().parse().expect("a number")),
            "--ligerito" => options.ligerito = value(),
            "--public" => options.public = true,
            "--accuracy" => options.accuracy = true,
            "--commit-quotient" => options.commit_quotient = true,
            other => panic!("unknown option {other}"),
        }
    }
    let names: Vec<&str> = if args[1] == "all" {
        vec!["mnist-16", "mnist-32", "mnist-100", "cifar-128", "cifar-256", "cifar-512"]
    } else {
        vec![args[1].as_str()]
    };
    for name in names {
        if let Err(error) = run(Path::new(&args[0]), name, &options) {
            eprintln!("{name}: {error}");
            std::process::exit(1);
        }
    }
}
