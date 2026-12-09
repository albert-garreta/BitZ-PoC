//! BEEP-Ligerito: Ligerito's basis opening with the BEEP fold, DEEP samples
//! made once per level.
//!
//! This is the construction of the BEEP paper (`~/BEEP/paper/main.typ`,
//! Construction "BEEP" and Construction "Code switching and BEEP folding",
//! Theorems `t:beep_soundness` and `t:beep_codeswitch`), on the recursion of
//! [`super::recursive_prover_with_basis`]: the same commitments, lane folds
//! (sumcheck rounds), query-induced bases, glue and final residual check.
//! What changes is how a level's folds are made sound.
//!
//! Flock's Johnson ladder makes each fold sound by mutual correlated
//! agreement (MCA) of the folded code, which costs a fold-challenge grind
//! that grows as the slack `η` to the Johnson radius shrinks, and it binds
//! each recursive commitment with out-of-domain samples. Here every level
//! instead starts with `m` DEEP samples, made once and used by all of the
//! level's folds:
//!
//! 1. Right after the level's commitment (for level 0, right after the
//!    opening's target and root) the verifier draws `m` points
//!    `z_1, …, z_m ∈ F^μ` (`μ` the level message's variable count) and the
//!    prover answers `b_i = MLE(f)(z_i)`.
//! 2. In each of the level's `k` fold rounds the prover sends, next to the
//!    sumcheck message, the slope `s_i = p_i(1) − p_i(0)` of the line
//!    `p_i(X) = MLE(f)(X, z_{i,j+1..})`, where `X` is the variable the round
//!    folds and `f` the running message. The claim `p_i(z_{i,j}) = b_i` fixes
//!    `p_i(0) = b_i + z_{i,j}·s_i`, so the slope is the part of the paper's
//!    pair `(b_{j,1}, b_{j,2})` that the link check does not determine, and
//!    the new claim is `b_i ← p_i(α) = b_i + s_i·(α + z_{i,j})` (no division,
//!    for every `z`). After the folds the claims are `MLE(f')(z_i^tail) =
//!    b_i` on the folded message `f'`, at the coordinates of `z_i` no round
//!    folded.
//! 3. At the next code switch these `m` claims are batched (fresh `γ_i`)
//!    with the query claims into the single basis the level introduces, so
//!    they cost no pass of their own. At the last level they are checked on
//!    `yr`, which the verifier receives in the clear.
//!
//! The `m` points of a level are not batched with anything before its
//! folds: the paper's code switch keeps the claim of its new sample apart
//! from the batched claims, which makes the batching error `1/|F|` with no
//! list size (Theorem `t:beep_codeswitch`, `κ'_3`).
//!
//! # Soundness accounting
//!
//! See [`beep_level_bits`]. Per level with code `C` (rate `ρ`, length `n`,
//! dimension `2^d`), `k` folds, `m` points over a field of `q` elements and
//! slack `η` (`δ = 1 − √ρ − η`, Johnson list size `L ≤ 1/(2η√((2^d−1)/n))`):
//!
//! * the round with the samples has error
//!   `L²((k+d)/q)^m/2 + Σ_j ε_j / p_j^{j−1}` with
//!   `ε_j = (qL)³((k−j+d)/q)^m / (t_j(t_j−1)(t_j−N))`, `N = max(2, 1+δn)`;
//! * fold round `i` has error `(t_i − 1)/q + Σ_{j>i}(⌈p_j q⌉ − 1)/q`,
//!   before its proof of work;
//! * the queries of the level have error `(√ρ + η)^Q`, before theirs.
//!
//! The thresholds `t_j` and `p_j` belong to the analysis only: the protocol
//! is the same for all of them. [`beep_level_bits`] takes `p_j = 2^a/q` for
//! `j ≥ 2` and `t_i − 1 = 2^{e} − (k−i)(2^a − 1)` with `2^{e−log q}` the fold
//! budget (`e = log q − target + fold_grinding`), so that every fold round
//! has error exactly `2^{−(target − fold_grinding)}`, and it picks the `a`
//! that makes the sampling error smallest.
//!
//! # Proof
//!
//! A [`LigeritoProof`]: `ood_values` holds the DEEP values in transcript
//! order (level 0's `m_0` answers, then its `k_0` rounds of `m_0` slopes,
//! then level 1's answers, …), `Σ_ℓ m_ℓ·(k_ℓ + 1)` values in all.

use super::*;
use crate::field::Gf128Product;
use ::field::{Gf128PreparedAcc, PreparedGf128Mul};
use rayon::prelude::*;

/// The opening's first observation (the target and the root follow).
pub const BEEP_LABEL: &[u8] = b"flock-ligerito-beep-v1";

/// `analysis_version` of the ladders [`beep_ladder`] builds.
pub const BEEP_ANALYSIS: &str = "beep_samples_once_multilinear_chain_v1";

/// Slacks `η` the solver tries at every level, largest first.
pub const BEEP_ETAS: &[f64] = &[0.05, 0.02, 0.01, 0.005, 0.002, 0.001, 0.0005];

/// Most DEEP points a level may take.
pub const BEEP_MAX_POINTS: usize = 64;

/// Fold grinding the solver may add on top of the least feasible one, to
/// save a sample point (a few bits are a few hashes per round).
pub const BEEP_EXTRA_FOLD_GRINDING: usize = 8;

// ===================================================================
// Soundness accounting
// ===================================================================

/// The errors of one level of a BEEP ladder, as `−log₂`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BeepLevelBits {
    /// Johnson list size bound `1/(2η√((2^d − 1)/n))` (not floored: an upper
    /// bound on the paper's `⌊·⌋`).
    pub list_size: f64,
    /// `δ·n` with `δ = 1 − √ρ − η`.
    pub delta_n: f64,
    /// The round with the DEEP samples (`κ'_1` of `t:beep_codeswitch`; at
    /// level 0 its term `L²ε_0/2` is kept although `t:beep_soundness` does
    /// not need it).
    pub sample_bits: f64,
    /// Each fold round, before its proof of work.
    pub fold_bits: f64,
    /// `a` of the thresholds `p_j = 2^a/|F|` (`j ≥ 2`).
    pub threshold_log: u32,
    /// The level's queries, before their proof of work: `Q·log₂(1/(√ρ+η))`.
    pub query_bits: f64,
}

/// `log₂ Σ 2^{x_i}`.
fn log2_sum_exp2(terms: &[f64]) -> f64 {
    let max = terms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !max.is_finite() {
        return max;
    }
    max + terms.iter().map(|&t| (t - max).exp2()).sum::<f64>().log2()
}

/// Johnson list size bound of the level's code at slack `eta`.
pub fn beep_list_size(log_inv_rate: usize, log_msg_cols: usize, eta: f64) -> f64 {
    let n = ((log_msg_cols + log_inv_rate) as f64).exp2();
    let dim = (log_msg_cols as f64).exp2();
    let one_minus_distance = (dim - 1.0) / n;
    if one_minus_distance <= 0.0 {
        return f64::INFINITY;
    }
    (1.0 / (2.0 * eta * one_minus_distance.sqrt())).max(1.0)
}

/// The errors of a BEEP level (see the module documentation): a code of
/// inverse rate `2^log_inv_rate` and dimension `2^log_msg_cols`, `folds`
/// fold rounds, `points` DEEP points, `fold_grinding` bits before each fold
/// challenge, `queries` queries, at slack `eta`, over a field of `2^log_q`
/// elements, with every fold round at `2^{−(target − fold_grinding)}`.
///
/// If no threshold is large enough for that fold error (`t ≥ N + 1` fails),
/// the least threshold `t = ⌈N⌉ + 1` is used and `fold_bits` is below
/// `target − fold_grinding`.
#[allow(clippy::too_many_arguments)]
pub fn beep_level_bits(
    log_inv_rate: usize,
    log_msg_cols: usize,
    folds: usize,
    eta: f64,
    points: usize,
    fold_grinding: usize,
    queries: usize,
    target: usize,
    log_q: f64,
) -> BeepLevelBits {
    let rho = (-(log_inv_rate as f64)).exp2();
    let n = ((log_msg_cols + log_inv_rate) as f64).exp2();
    let delta = 1.0 - rho.sqrt() - eta;
    let delta_n = delta * n;
    let big_n = (1.0 + delta_n).max(2.0);
    let list = beep_list_size(log_inv_rate, log_msg_cols, eta);
    let log_l = list.log2();
    let d = log_msg_cols as f64;
    let k = folds;
    let m = points as f64;
    let query_bits = queries as f64 * paper_per_query_bits(log_inv_rate, eta);

    // log₂ of the sampling error for thresholds `t` (t_1, …, t_k, as
    // `t − 1`) and `p_j = 2^a/q`.
    let sample_log = |t_minus_1: &dyn Fn(usize) -> f64, a: f64| -> f64 {
        let mut terms = Vec::with_capacity(k + 1);
        for j in 1..=k {
            let tm1 = t_minus_1(j);
            let t = tm1 + 1.0;
            let vars = (k - j) as f64 + d;
            let eps = 3.0 * (log_q + log_l) + m * (vars.log2() - log_q)
                - t.log2()
                - tm1.log2()
                - (t - big_n).log2();
            let union = if j >= 2 {
                (j - 1) as f64 * (log_q - a)
            } else {
                0.0
            };
            terms.push(eps + union);
        }
        // Binding of the new oracle (code switch): L²·((k+d)/q)^m / 2.
        terms.push(2.0 * log_l + m * ((k as f64 + d).log2() - log_q) - 1.0);
        log2_sum_exp2(&terms)
    };

    let budget = log_q - target as f64 + fold_grinding as f64;
    let mut best: Option<(f64, u32)> = None;
    if budget >= 0.0 && budget.fract() == 0.0 {
        let b = budget.exp2();
        for a in 0..=(budget as u32) {
            let p = f64::from(a).exp2();
            // t_i − 1 = B − (k − i)(P − 1); t_1 is the smallest.
            let t1_minus_1 = b - (k.saturating_sub(1)) as f64 * (p - 1.0);
            if t1_minus_1 < big_n {
                break;
            }
            let tm1 = |i: usize| b - (k - i) as f64 * (p - 1.0);
            let log_err = sample_log(&tm1, f64::from(a));
            if best.is_none_or(|(bits, _)| -log_err > bits) {
                best = Some((-log_err, a));
            }
        }
    }
    match best {
        Some((sample_bits, a)) => BeepLevelBits {
            list_size: list,
            delta_n,
            sample_bits,
            fold_bits: log_q - budget,
            threshold_log: a,
            query_bits,
        },
        None => {
            // The least threshold the theorem allows.
            let t_minus_1 = big_n.ceil();
            let log_err = sample_log(&|_| t_minus_1, log_q);
            BeepLevelBits {
                list_size: list,
                delta_n,
                sample_bits: -log_err,
                fold_bits: log_q - t_minus_1.log2(),
                threshold_log: 0,
                query_bits,
            }
        }
    }
}

/// [`beep_level_bits`] for a level of a security config (its own target).
pub fn beep_level_bits_of(level: &LigeritoLevelConfig, log_q: f64) -> Option<BeepLevelBits> {
    if level.regime != SoundnessRegime::Beep {
        return None;
    }
    Some(beep_level_bits(
        level.log_inv_rate,
        level.log_msg_cols,
        level.log_num_interleaved,
        level.eta?,
        level.ood_samples,
        level.fold_grinding_bits,
        level.queries,
        level.target_security_bits,
        log_q,
    ))
}

/// One solved BEEP level.
#[derive(Clone, Debug)]
struct SolvedLevel {
    eta: f64,
    points: usize,
    fold_grinding: usize,
    queries: usize,
    bits: BeepLevelBits,
    bytes: f64,
}

/// The cheapest BEEP level of a shape: for each slack of [`BEEP_ETAS`] the
/// least query count, then for each fold grinding from the least feasible
/// one up to [`BEEP_EXTRA_FOLD_GRINDING`] more the least point count; the
/// estimated proof bytes decide, then less grinding, then the larger slack.
fn solve_beep_level(
    log_inv_rate: usize,
    log_msg_cols: usize,
    folds: usize,
    target: usize,
    query_grinding: usize,
    log_q: f64,
) -> Result<SolvedLevel, String> {
    let positions = 1usize << (log_msg_cols + log_inv_rate);
    let mut best: Option<SolvedLevel> = None;
    for &eta in BEEP_ETAS {
        if 1.0 - (-(log_inv_rate as f64) / 2.0).exp2() - eta <= 0.0 {
            continue;
        }
        let per_q = paper_per_query_bits(log_inv_rate, eta);
        let need = target.saturating_sub(query_grinding) as f64;
        let queries = ((need / per_q) - 1e-9).ceil().max(1.0) as usize;
        if queries > positions {
            continue;
        }
        // Least fold grinding with a feasible threshold.
        let rho = (-(log_inv_rate as f64)).exp2();
        let big_n = (1.0 + (1.0 - rho.sqrt() - eta) * positions as f64).max(2.0);
        let least = ((big_n.log2() - (log_q - target as f64)).ceil().max(0.0)) as usize;
        for fold_grinding in least..=least + BEEP_EXTRA_FOLD_GRINDING {
            if fold_grinding > 32 {
                break;
            }
            let Some(points) = (1..=BEEP_MAX_POINTS).find(|&m| {
                let bits = beep_level_bits(
                    log_inv_rate,
                    log_msg_cols,
                    folds,
                    eta,
                    m,
                    fold_grinding,
                    queries,
                    target,
                    log_q,
                );
                bits.fold_bits + fold_grinding as f64 + 1e-9 >= target as f64
                    && bits.sample_bits >= target as f64 + 1e-9
            }) else {
                continue;
            };
            let bits = beep_level_bits(
                log_inv_rate,
                log_msg_cols,
                folds,
                eta,
                points,
                fold_grinding,
                queries,
                target,
                log_q,
            );
            // Echoed DEEP values (proof struct and transcript), opened rows,
            // and a multi-proof of about log₂(n/Q) hashes per query.
            let path = ((positions as f64).log2() - (queries as f64).log2()).max(0.0);
            let bytes = 32.0 * (points * (folds + 1)) as f64
                + queries as f64 * (16.0 * (1u64 << folds) as f64 + 32.0 * path);
            let candidate = SolvedLevel {
                eta,
                points,
                fold_grinding,
                queries,
                bits,
                bytes,
            };
            let better = match &best {
                None => true,
                Some(b) => (candidate.bytes, candidate.fold_grinding) < (b.bytes, b.fold_grinding),
            };
            if better {
                best = Some(candidate);
            }
        }
    }
    best.ok_or_else(|| {
        format!(
            "no BEEP level at target {target} for log_inv_rate {log_inv_rate}, \
             log_msg_cols {log_msg_cols}, {folds} folds"
        )
    })
}

/// A BEEP ladder for `2^m` committed bits: level 0 at inverse rate
/// `2^r0` with `k0` lane folds, then levels of `k_rec` folds at one more
/// rate bit each until at most `final_log` variables remain (the shape of
/// the crate's custom Johnson ladders), every level solved by
/// [`solve_beep_level`] at `target` bits with `query_grinding` bits before
/// its queries.
pub fn beep_ladder(
    m: usize,
    r0: usize,
    k0: usize,
    k_rec: usize,
    final_log: usize,
    target: usize,
    query_grinding: usize,
    hash: &str,
) -> Result<LigeritoSecurityConfig, String> {
    let log_q = ANALYSIS_LOG_Q;
    let log_n = m
        .checked_sub(crate::pcs::LOG_PACKING)
        .ok_or("BEEP ladder: fewer bits than one packed element")?;
    if k0 == 0 || k0 >= log_n || k_rec == 0 {
        return Err("BEEP ladder: lane folds out of range".into());
    }
    if target == 0 || target > 128 || query_grinding > target {
        return Err(format!("BEEP ladder: target {target} out of range"));
    }
    let mut shapes = vec![(log_n - k0, k0, r0)];
    let mut n_run = log_n - k0;
    let mut rate = r0;
    while n_run > final_log {
        let kr = k_rec.min(n_run);
        rate += 1;
        shapes.push((n_run - kr, kr, rate));
        n_run -= kr;
    }
    let mut levels = Vec::with_capacity(shapes.len());
    for &(log_msg_cols, folds, log_inv_rate) in &shapes {
        if log_msg_cols == 0 {
            return Err("BEEP ladder: a level with a one-column message".into());
        }
        let s = solve_beep_level(
            log_inv_rate,
            log_msg_cols,
            folds,
            target,
            query_grinding,
            log_q,
        )?;
        levels.push(LigeritoLevelConfig {
            log_inv_rate,
            log_msg_cols,
            log_num_interleaved: folds,
            k_recursive: folds,
            regime: SoundnessRegime::Beep,
            eta: Some(s.eta),
            proximity_loss: None,
            queries: s.queries,
            grinding_bits: query_grinding,
            fold_grinding_bits: s.fold_grinding,
            ood_samples: s.points,
            target_security_bits: target,
            expected_eps_pg_bits: s.bits.fold_bits,
            expected_eps_query_bits: s.bits.query_bits,
            expected_eps_ood_bits: Some(s.bits.sample_bits),
        });
    }
    let cfg = LigeritoSecurityConfig {
        m,
        log_n,
        initial_k: k0,
        target_security_bits: target,
        analysis_version: BEEP_ANALYSIS.into(),
        field: "f128".into(),
        hash: hash.into(),
        grinding_step: GrindingStep::PostCommitPreQueries,
        levels,
        final_block: FinalBlockConfig { yr_log_n: n_run },
    };
    cfg.validate()?;
    Ok(cfg)
}

/// Whether a security config is a BEEP ladder (every level in the BEEP
/// regime; [`LigeritoSecurityConfig::validate`] refuses a mix).
pub fn is_beep(config: &LigeritoSecurityConfig) -> bool {
    config
        .levels
        .first()
        .is_some_and(|level| level.regime == SoundnessRegime::Beep)
}

/// The number of DEEP values a proof under `config` carries.
pub fn deep_value_count(config: &VerifierConfig) -> Option<usize> {
    let mut total = 0usize;
    for level in 0..=config.recursive_steps {
        let k = level_folds(config.initial_k, &config.recursive_ks, level)?;
        let m = *config.ood_samples.get(level)?;
        total = total.checked_add(m.checked_mul(k.checked_add(1)?)?)?;
    }
    Some(total)
}

/// The number of fold proofs of work a proof under `config` carries.
pub fn fold_nonce_count(config: &VerifierConfig) -> Option<usize> {
    let mut total = 0usize;
    for level in 0..=config.recursive_steps {
        let k = level_folds(config.initial_k, &config.recursive_ks, level)?;
        if config.fold_grinding_bits.get(level).copied().unwrap_or(0) > 0 {
            total = total.checked_add(k)?;
        }
    }
    Some(total)
}

/// The number of sumcheck messages a proof under `config` carries: the
/// first, one per fold, one per introduce.
pub fn sumcheck_message_count(config: &VerifierConfig) -> Option<usize> {
    let mut total = 1usize.checked_add(config.recursive_steps)?;
    for level in 0..=config.recursive_steps {
        total = total.checked_add(level_folds(config.initial_k, &config.recursive_ks, level)?)?;
    }
    Some(total)
}

fn level_folds(initial_k: usize, recursive_ks: &[usize], level: usize) -> Option<usize> {
    if level == 0 {
        Some(initial_k)
    } else {
        recursive_ks.get(level - 1).copied()
    }
}

// ===================================================================
// DEEP claims
// ===================================================================

/// The multilinear extension of `evals` (LSB-first, as [`partial_eval_lsb`])
/// at `point`, `point.len() = log₂ evals.len()`.
pub(crate) fn mle_at(evals: &[Gf128], point: &[Gf128]) -> Gf128 {
    assert_eq!(evals.len(), 1usize << point.len(), "MLE point arity");
    let mut cur = evals.to_vec();
    for &r in point {
        let half = cur.len() / 2;
        for i in 0..half {
            let (a, b) = (cur[2 * i], cur[2 * i + 1]);
            cur[i] = a + (a + b) * r;
        }
        cur.truncate(half);
    }
    cur[0]
}

/// Variables of the inner block of [`deep_partial_evals`]: its `eq` table
/// is split there, and a block (`2^7` columns times the lanes, 32 KiB at 16
/// lanes) and the block's prepared weights stay in a core's L1.
const DEEP_LO_VARS: usize = 7;

/// Below this many elements the kernels below stay on one thread.
const DEEP_PAR_MIN: usize = 1 << 14;

/// Points whose accumulators [`deep_partial_evals`] keeps in registers at
/// once (two NEON registers each).
const DEEP_GROUP: usize = 8;

/// Elements from which [`deep_partial_evals`] and [`add_eq_claims`] run on
/// the all-core (P+E) pool, as large Merkle trees do (`merkle_use_all_cores`):
/// both are flat parallel passes with one join, which drain around slow
/// cores. Below this the hop and the waking of that pool cost more than the
/// E-cores give back. Measured on an Apple M5 Pro (6P+12E) inside BitZ's
/// 6-thread prover pool (`bitz_bench`, `beep:1:4`, 3 seeds): the hop saves
/// 0.03, 0.18 and 0.64 ms of the opening at `2^19`, `2^20` and `2^21`
/// elements (n = 26, 27, 28), and `bench_pool_hop` shows it losing below
/// `2^19`.
const DEEP_ALLCORE_MIN_LEN: usize = 1 << 19;

/// Whether a kernel pass over `len` elements hops to the all-core pool.
/// `BEEP_PCORES_ONLY` in the environment keeps it on the caller's pool (an
/// A/B toggle, as `MERKLE_PCORES_ONLY` is for Merkle trees). The pool never
/// changes the output: every sum is an XOR, exact in any order.
fn deep_use_all_cores(len: usize) -> bool {
    len >= DEEP_ALLCORE_MIN_LEN
        && std::env::var_os("BEEP_PCORES_ONLY").is_none()
        && crate::all_core_pool().current_num_threads() > rayon::current_num_threads()
}

/// `Σ_c x_c·w_{c,j}` over one lane of one block, for `G` points: `rows` are
/// the block's rows (`lanes` elements each), `weights` the prepared weights
/// `[c][j]` of the `G` points (`stride` apart per column). One read of each
/// element serves the `G` points, whose accumulators stay in registers.
#[inline(always)]
fn lane_sums<const G: usize>(
    rows: &[Gf128],
    lanes: usize,
    lane: usize,
    weights: &[PreparedGf128Mul],
    stride: usize,
) -> [Gf128; G] {
    let mut acc = [Gf128PreparedAcc::zero(); G];
    for (row, w) in rows.chunks_exact(lanes).zip(weights.chunks_exact(stride)) {
        let x = row[lane];
        for (a, p) in acc.iter_mut().zip(&w[..G]) {
            a.add_mul(&x, p);
        }
    }
    acc.map(Gf128PreparedAcc::reduce)
}

/// For every point `i`, the lane vector
/// `W_i[lane] = Σ_c eq(tail_i, c) · f[c·2^k + lane]`: the multilinear
/// extension of each of `f`'s `2^k` lanes (the low `k` index bits) at the
/// point's column coordinates `tail_i` (its last `log₂|f| − k`).
///
/// One pass over `f`, `m` products per element. The `eq` tables are split
/// after [`DEEP_LO_VARS`] variables: the low factors are prepared once
/// ([`PreparedGf128Mul`], reused by every block), each block of `2^7`
/// columns is summed lane by lane against them with the points'
/// accumulators in registers ([`lane_sums`]), and each block's sums are
/// scaled by the high factors.
pub(crate) fn deep_partial_evals(f: &[Gf128], k: usize, tails: &[&[Gf128]]) -> Vec<Vec<Gf128>> {
    if deep_use_all_cores(f.len()) {
        crate::all_core_pool().install(|| deep_partial_evals_with(f, k, tails, DEEP_LO_VARS))
    } else {
        deep_partial_evals_with(f, k, tails, DEEP_LO_VARS)
    }
}

fn deep_partial_evals_with(
    f: &[Gf128],
    k: usize,
    tails: &[&[Gf128]],
    lo_vars: usize,
) -> Vec<Vec<Gf128>> {
    let m = tails.len();
    if m == 0 {
        return Vec::new();
    }
    assert!(
        f.len().is_power_of_two(),
        "message length must be a power of two"
    );
    let n = f.len().trailing_zeros() as usize;
    assert!(n >= k, "more lane variables than message variables");
    let d = n - k;
    assert!(tails.iter().all(|t| t.len() == d), "DEEP point arity");
    let lanes = 1usize << k;
    let d_lo = d.min(lo_vars);
    let d_hi = d - d_lo;
    // Prepared low weights, `[c_lo][i]`: one column's `m` weights adjacent.
    let eq_lo: Vec<Vec<Gf128>> = tails.iter().map(|t| build_eq_table(&t[..d_lo])).collect();
    let mut prepared = Vec::with_capacity(m << d_lo);
    for c in 0..1usize << d_lo {
        prepared.extend(eq_lo.iter().map(|eq| PreparedGf128Mul::new(eq[c])));
    }
    let eq_hi: Vec<Vec<Gf128>> = tails.iter().map(|t| build_eq_table(&t[d_lo..])).collect();
    let block = lanes << d_lo;
    let width = m * lanes;
    // Adds block `h`'s contribution to `outer` (`[i][lane]`, unreduced).
    let body = |h: usize, outer: &mut [Gf128Product]| {
        let rows = &f[h * block..(h + 1) * block];
        let mut g0 = 0;
        while g0 < m {
            let g = (m - g0).min(DEEP_GROUP);
            let weights = &prepared[g0..];
            for lane in 0..lanes {
                let mut sums = [Gf128::ZERO; DEEP_GROUP];
                macro_rules! group {
                    ($($n:literal),*) => {
                        match g {
                            $($n => sums[..$n].copy_from_slice(
                                &lane_sums::<$n>(rows, lanes, lane, weights, m),
                            ),)*
                            _ => unreachable!("a group has 1..=DEEP_GROUP points"),
                        }
                    };
                }
                group!(1, 2, 3, 4, 5, 6, 7, 8);
                for (j, &v) in sums[..g].iter().enumerate() {
                    let i = g0 + j;
                    outer[i * lanes + lane] ^= eq_hi[i][h].mul_unreduced(v);
                }
            }
            g0 += g;
        }
    };
    let hi_count = 1usize << d_hi;
    let outer: Vec<Gf128Product> = if f.len() >= DEEP_PAR_MIN && hi_count > 1 {
        (0..hi_count)
            .into_par_iter()
            .fold(
                || vec![Gf128Product::zero(); width],
                |mut outer, h| {
                    body(h, &mut outer);
                    outer
                },
            )
            .reduce(
                || vec![Gf128Product::zero(); width],
                |mut a, b| {
                    for (x, y) in a.iter_mut().zip(b) {
                        *x ^= y;
                    }
                    a
                },
            )
    } else {
        let mut outer = vec![Gf128Product::zero(); width];
        for h in 0..hi_count {
            body(h, &mut outer);
        }
        outer
    };
    (0..m)
        .map(|i| {
            (0..lanes)
                .map(|lane| outer[i * lanes + lane].reduce())
                .collect()
        })
        .collect()
}

/// Variables of the inner block of [`add_eq_claims`].
const ADD_LO_VARS: usize = 10;

/// `basis[x] += Σ_i γ_i · eq(point_i, x)`, in one pass: the `eq` tables are
/// split after [`ADD_LO_VARS`] variables, each block's `m` coefficients
/// `γ_i·eq_hi_i(h)` prepared once and applied to the low tables (`m`
/// products per element, one reduction).
pub(crate) fn add_eq_claims(basis: &mut [Gf128], points: &[&[Gf128]], gammas: &[Gf128]) {
    if deep_use_all_cores(basis.len()) {
        crate::all_core_pool().install(|| add_eq_claims_with(basis, points, gammas, ADD_LO_VARS));
    } else {
        add_eq_claims_with(basis, points, gammas, ADD_LO_VARS);
    }
}

fn add_eq_claims_with(basis: &mut [Gf128], points: &[&[Gf128]], gammas: &[Gf128], lo_vars: usize) {
    let m = points.len();
    assert_eq!(m, gammas.len());
    if m == 0 {
        return;
    }
    assert!(basis.len().is_power_of_two());
    let n = basis.len().trailing_zeros() as usize;
    assert!(points.iter().all(|p| p.len() == n), "claim point arity");
    let lo = n.min(lo_vars);
    let mut eq_lo_t = vec![Gf128::ZERO; m << lo];
    for (i, p) in points.iter().enumerate() {
        for (c, v) in build_eq_table(&p[..lo]).into_iter().enumerate() {
            eq_lo_t[c * m + i] = v;
        }
    }
    let eq_hi: Vec<Vec<Gf128>> = points
        .iter()
        .zip(gammas)
        .map(|(p, &g)| {
            build_eq_table(&p[lo..])
                .into_iter()
                .map(|v| v * g)
                .collect()
        })
        .collect();
    let body = |h: usize, chunk: &mut [Gf128]| {
        let coeffs: Vec<PreparedGf128Mul> =
            eq_hi.iter().map(|e| PreparedGf128Mul::new(e[h])).collect();
        for (slot, w) in chunk.iter_mut().zip(eq_lo_t.chunks_exact(m)) {
            let mut acc = Gf128PreparedAcc::zero();
            for (e, c) in w.iter().zip(&coeffs) {
                acc.add_mul(e, c);
            }
            *slot += acc.reduce();
        }
    };
    if basis.len() >= DEEP_PAR_MIN && n > lo {
        basis
            .par_chunks_mut(1 << lo)
            .enumerate()
            .for_each(|(h, chunk)| body(h, chunk));
    } else {
        for (h, chunk) in basis.chunks_mut(1 << lo).enumerate() {
            body(h, chunk);
        }
    }
}

/// One level's DEEP claims, prover side: the points, the running claimed
/// values and the lane vectors [`deep_partial_evals`] gives, folded along.
struct DeepProver {
    points: Vec<Vec<Gf128>>,
    values: Vec<Gf128>,
    lanes: Vec<Vec<Gf128>>,
    folds: usize,
    round: usize,
}

impl DeepProver {
    /// Draw `count` points over `f`'s variables, send `MLE(f)(z_i)`.
    fn sample<Ch: Challenger>(
        challenger: &mut Ch,
        f: &[Gf128],
        folds: usize,
        count: usize,
        out: &mut Vec<Gf128>,
    ) -> Self {
        let vars = f.len().trailing_zeros() as usize;
        let points: Vec<Vec<Gf128>> = (0..count)
            .map(|_| challenger.sample_f128_vec(vars))
            .collect();
        let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[folds..]).collect();
        let lanes = deep_partial_evals(f, folds, &tails);
        let values: Vec<Gf128> = lanes
            .iter()
            .zip(&points)
            .map(|(w, p)| mle_at(w, &p[..folds]))
            .collect();
        for &v in &values {
            challenger.observe_f128(v);
        }
        out.extend_from_slice(&values);
        Self {
            points,
            values,
            lanes,
            folds,
            round: 0,
        }
    }

    /// Send this round's slopes (`p_i(1) − p_i(0)`).
    fn send_slopes<Ch: Challenger>(&self, challenger: &mut Ch, out: &mut Vec<Gf128>) -> Vec<Gf128> {
        debug_assert!(self.round < self.folds);
        let j = self.round;
        let slopes: Vec<Gf128> = self
            .lanes
            .iter()
            .zip(&self.points)
            .map(|(w, p)| {
                let diff: Vec<Gf128> = w.chunks_exact(2).map(|c| c[0] + c[1]).collect();
                mle_at(&diff, &p[j + 1..self.folds])
            })
            .collect();
        for &s in &slopes {
            challenger.observe_f128(s);
        }
        out.extend_from_slice(&slopes);
        slopes
    }

    /// Fold the claims at the round's challenge.
    fn fold(&mut self, slopes: &[Gf128], r: Gf128) {
        let j = self.round;
        for (((v, w), p), &s) in self
            .values
            .iter_mut()
            .zip(&mut self.lanes)
            .zip(&self.points)
            .zip(slopes)
        {
            *v += s * (r + p[j]);
            *w = partial_eval_lsb(w, &[r]);
            debug_assert_eq!(mle_at(w, &p[j + 1..self.folds]), *v);
        }
        self.round += 1;
    }

    /// The claims on the folded message: `(tail_i, b_i)`.
    fn into_claims(self) -> DeepClaims {
        debug_assert_eq!(self.round, self.folds);
        DeepClaims {
            points: self.points,
            values: self.values,
            folds: self.folds,
        }
    }
}

/// One level's DEEP claims after (or, verifier side, during) its folds.
struct DeepClaims {
    points: Vec<Vec<Gf128>>,
    values: Vec<Gf128>,
    folds: usize,
}

impl DeepClaims {
    fn tails(&self) -> Vec<&[Gf128]> {
        self.points.iter().map(|p| &p[self.folds..]).collect()
    }

    /// `Σ_i γ_i b_i`.
    fn batched_value(&self, gammas: &[Gf128]) -> Gf128 {
        self.values
            .iter()
            .zip(gammas)
            .fold(Gf128::ZERO, |acc, (&v, &g)| acc + v * g)
    }
}

// ===================================================================
// Prover
// ===================================================================

/// Phases of [`recursive_prover_with_basis_beep`]'s `LIG_PROVE_TRACE` lines.
const PHASES: [&str; 11] = [
    "L0 DEEP samples (one pass over f)",
    "L0 sumcheck (first message + folds)",
    "recursive commits (NTT + Merkle)",
    "DEEP samples L1+",
    "query grinding",
    "opens (rows + multi-proof)",
    "induce",
    "DEEP claims into the basis",
    "introduce + glue",
    "folds L1+",
    "final (yr, last queries)",
];
const P_DEEP0: usize = 0;
const P_FOLDS0: usize = 1;
const P_COMMIT: usize = 2;
const P_DEEP: usize = 3;
const P_GRIND: usize = 4;
const P_OPEN: usize = 5;
const P_INDUCE: usize = 6;
const P_CLAIMS: usize = 7;
const P_GLUE: usize = 8;
const P_FOLDS: usize = 9;
const P_FINAL: usize = 10;

/// The BEEP-Ligerito opening of `Σ_x f(x)·b(x) = target` for the message `f`
/// committed as (`l0_codeword`, `l0_tree`) under `config` (whose
/// `ood_samples[ℓ]` is the number of DEEP points of level `ℓ`, and whose
/// `fold_grinding_bits[ℓ]` is ground before every fold challenge of level
/// `ℓ`). `first_msg`, when given, is the first sumcheck message, computed by
/// the caller while building `b`.
#[allow(clippy::too_many_arguments)]
pub fn recursive_prover_with_basis_beep<'a, Ch: Challenger>(
    config: &ProverConfig,
    packed_witness: impl Into<Cow<'a, [Gf128]>>,
    b_initial: Vec<Gf128>,
    target: Gf128,
    l0_codeword: &[Gf128],
    l0_tree: &[Hash],
    first_msg: Option<SumcheckMessage>,
    challenger: &mut Ch,
) -> LigeritoProof {
    let packed_witness = packed_witness.into();
    let log_n = packed_witness.len().trailing_zeros() as usize;
    let r = config.recursive_steps;
    let initial_k = config.initial_k;
    assert_eq!(packed_witness.len(), 1usize << log_n);
    assert_eq!(b_initial.len(), 1usize << log_n);
    assert_eq!(config.recursive_ks.len(), r);
    assert_eq!(config.log_inv_rates.len(), r + 1);
    assert_eq!(config.ood_samples.len(), r + 1);
    assert!(r >= 1);
    assert!(
        config.ood_samples.iter().all(|&m| m >= 1),
        "every BEEP level takes DEEP points"
    );

    let trace = std::env::var("LIG_PROVE_TRACE").is_ok();
    let t_total = std::time::Instant::now();
    // Phase times for `LIG_PROVE_TRACE`.
    let mut tm = [std::time::Duration::ZERO; PHASES.len()];
    let mut clock = std::time::Instant::now();
    let mut lap = |phase: usize, tm: &mut [std::time::Duration]| {
        let now = std::time::Instant::now();
        tm[phase] += now - clock;
        clock = now;
    };

    let log_inv_rate_0 = config.log_inv_rates[0];
    let block_len_0 = 1usize << (log_n - initial_k + log_inv_rate_0);
    let lanes_0 = 1usize << initial_k;
    assert_eq!(l0_codeword.len(), block_len_0 * lanes_0);
    assert_eq!(l0_tree.len(), 2 * block_len_0 - 1);
    let initial_root = *l0_tree.last().expect("nonempty initial Merkle tree");
    let fold_bits = |lvl: usize| config.fold_grinding_bits.get(lvl).copied().unwrap_or(0) as u32;

    challenger.observe_label(BEEP_LABEL);
    challenger.observe_f128(target);
    challenger.observe_bytes(&initial_root);

    let mut deep_values: Vec<Gf128> = Vec::new();
    let mut fold_grinding_nonces: Vec<u64> = Vec::new();

    // Level 0: the DEEP samples, before any fold challenge.
    let mut deep = DeepProver::sample(
        challenger,
        &packed_witness,
        initial_k,
        config.ood_samples[0],
        &mut deep_values,
    );
    lap(P_DEEP0, &mut tm);

    let (mut sc_prover, start_msg) = match first_msg {
        Some(msg) => SumcheckProver::new_with_first_msg(packed_witness, b_initial, target, msg),
        None => SumcheckProver::new(packed_witness, b_initial, target),
    };
    challenger.observe_f128(start_msg.u_0);
    challenger.observe_f128(start_msg.u_2);

    // Level 0's folds, with Flock's lookahead passes (see
    // `recursive_prover_with_basis_initial_impl`).
    let use_lookahead = {
        let n = sc_prover.f_len();
        n >= (1 << 14) && (n >> initial_k) >= 16
    } && std::env::var("LIG_LOOKAHEAD_DISABLE").is_err();
    let mut lookahead: Option<FoldLookahead> = None;
    let mut level_rs = Vec::with_capacity(initial_k);
    for _ in 0..initial_k {
        let slopes = deep.send_slopes(challenger, &mut deep_values);
        let bits = fold_bits(0);
        if bits > 0 {
            fold_grinding_nonces.push(challenger.grind_pow(bits));
        }
        let ri = challenger.sample_f128();
        let msg = if !use_lookahead {
            sc_prover.fold(ri)
        } else if let Some(la) = lookahead.take() {
            sc_prover.fold_skip(&la, ri)
        } else if sc_prover.has_pending_fold() {
            let (msg, la) = sc_prover.fold2_lookahead(ri);
            lookahead = Some(la);
            msg
        } else {
            let (msg, la) = sc_prover.fold1_lookahead(ri);
            lookahead = Some(la);
            msg
        };
        challenger.observe_f128(msg.u_0);
        challenger.observe_f128(msg.u_2);
        deep.fold(&slopes, ri);
        level_rs.push(ri);
    }
    sc_prover.drain_pending_fold();
    let mut claims = deep.into_claims();
    lap(P_FOLDS0, &mut tm);

    // The level whose commitment the next queries open: level 0's codeword
    // first, then the recursive ones.
    enum Opened {
        Initial,
        Recursive(LigeroWitness),
    }
    let mut opened = Opened::Initial;
    let mut initial_proof: Option<RecursiveProof> = None;
    let mut recursive_roots: Vec<Hash> = Vec::with_capacity(r);
    let mut recursive_proofs: Vec<RecursiveProof> = Vec::with_capacity(r.saturating_sub(1));
    let mut grinding_nonces: Vec<u64> = Vec::with_capacity(r + 1);

    for level in 1..=r {
        // Commit level `level`'s message (the folded one).
        let n_level = sc_prover.f().len().trailing_zeros() as usize;
        let k_level = config.recursive_ks[level - 1];
        assert!(n_level >= k_level);
        let log_msg_cols = n_level - k_level;
        let log_inv_rate = config.log_inv_rates[level];
        let ntt = AdditiveNttF128::standard(log_msg_cols + log_inv_rate);
        let wtns = ligero_commit(
            sc_prover.f(),
            log_msg_cols,
            k_level,
            log_inv_rate,
            &ntt,
            config.merkle_hash,
        );
        let root = wtns.root();
        challenger.observe_bytes(&root);
        recursive_roots.push(root);
        lap(P_COMMIT, &mut tm);

        // Its DEEP samples (the code switch's first round).
        let mut deep = DeepProver::sample(
            challenger,
            sc_prover.f(),
            k_level,
            config.ood_samples[level],
            &mut deep_values,
        );
        lap(P_DEEP, &mut tm);

        // Queries of the previous level, the batching of their claims with
        // the previous level's DEEP claims.
        grinding_nonces.push(challenger.grind_pow(config.grinding_bits[level - 1] as u32));
        lap(P_GRIND, &mut tm);
        let (prev_block_len, prev_lanes) = match &opened {
            Opened::Initial => (block_len_0, lanes_0),
            Opened::Recursive(w) => (w.block_len, 1usize << config.recursive_ks[level - 2]),
        };
        let queries =
            sample_distinct_queries(challenger, prev_block_len, config.queries[level - 1]);
        let alpha = challenger.sample_f128_vec(ceil_log2(config.queries[level - 1]));
        let gammas = challenger.sample_f128_vec(claims.points.len());
        let opened_rows: Vec<Vec<Gf128>> = match &opened {
            Opened::Initial => queries
                .iter()
                .map(|&q| l0_codeword[q * prev_lanes..(q + 1) * prev_lanes].to_vec())
                .collect(),
            Opened::Recursive(w) => queries.iter().map(|&q| w.row(q).to_vec()).collect(),
        };
        let merkle_proof = match &opened {
            Opened::Initial => merkle_multi_proof_for(l0_tree, block_len_0, &queries),
            Opened::Recursive(w) => merkle_multi_proof_for(&w.tree, w.block_len, &queries),
        };
        lap(P_OPEN, &mut tm);
        let sks_vks = eval_sk_at_vks(n_level);
        let (mut basis, mut enforced) = induce_sumcheck_poly_auto(
            n_level,
            config.log_inv_rates[level - 1],
            &sks_vks,
            &opened_rows,
            &level_rs,
            &queries,
            &alpha,
        );
        lap(P_INDUCE, &mut tm);
        add_eq_claims(&mut basis, &claims.tails(), &gammas);
        enforced += claims.batched_value(&gammas);
        lap(P_CLAIMS, &mut tm);
        let proof = RecursiveProof {
            opened_rows,
            merkle_proof,
        };
        match opened {
            Opened::Initial => initial_proof = Some(proof),
            Opened::Recursive(_) => recursive_proofs.push(proof),
        }
        let intro = sc_prover.introduce_new(basis, enforced);
        challenger.observe_f128(intro.u_0);
        challenger.observe_f128(intro.u_2);
        let beta = challenger.sample_f128();
        sc_prover.glue(beta);
        lap(P_GLUE, &mut tm);

        // Level `level`'s folds.
        level_rs = Vec::with_capacity(k_level);
        for _ in 0..k_level {
            let slopes = deep.send_slopes(challenger, &mut deep_values);
            let bits = fold_bits(level);
            if bits > 0 {
                fold_grinding_nonces.push(challenger.grind_pow(bits));
            }
            let ri = challenger.sample_f128();
            let msg = sc_prover.fold(ri);
            challenger.observe_f128(msg.u_0);
            challenger.observe_f128(msg.u_2);
            deep.fold(&slopes, ri);
            level_rs.push(ri);
        }
        claims = deep.into_claims();
        opened = Opened::Recursive(wtns);
        lap(P_FOLDS, &mut tm);
    }

    // The final message in the clear, then the last level's queries.
    let Opened::Recursive(last) = opened else {
        unreachable!("r ≥ 1")
    };
    let (yr, sumcheck_transcript) = sc_prover.finish();
    for &v in &yr {
        challenger.observe_f128(v);
    }
    debug_assert!(
        claims
            .tails()
            .iter()
            .zip(&claims.values)
            .all(|(t, &v)| mle_at(&yr, t) == v)
    );
    grinding_nonces.push(challenger.grind_pow(config.grinding_bits[r] as u32));
    let queries_last = sample_distinct_queries(challenger, last.block_len, config.queries[r]);
    let opened_rows_last: Vec<Vec<Gf128>> =
        queries_last.iter().map(|&q| last.row(q).to_vec()).collect();
    let merkle_proof_last = merkle_multi_proof_for(&last.tree, last.block_len, &queries_last);
    lap(P_FINAL, &mut tm);
    if trace {
        eprintln!(
            "[lig-beep-prove] total = {:.2} ms ({} DEEP values)",
            t_total.elapsed().as_secs_f64() * 1e3,
            deep_values.len(),
        );
        for (name, t) in PHASES.iter().zip(&tm) {
            eprintln!("  {name:<40} {:.3} ms", t.as_secs_f64() * 1e3);
        }
    }
    LigeritoProof {
        initial_root,
        initial_proof: initial_proof.expect("r ≥ 1 opens level 0"),
        recursive_roots,
        recursive_proofs,
        final_proof: FinalProof {
            yr,
            opened_rows: opened_rows_last,
            merkle_proof: merkle_proof_last,
        },
        sumcheck_transcript,
        grinding_nonces,
        ood_values: deep_values,
        fold_grinding_nonces,
    }
}

// ===================================================================
// Verifier
// ===================================================================

/// The verifier's position in a proof's flat vectors (whose lengths
/// [`recursive_verifier_with_basis_succinct_beep`] checks first).
struct Cursor<'p> {
    proof: &'p LigeritoProof,
    deep: usize,
    tx: usize,
    fold_nonce: usize,
}

impl Cursor<'_> {
    fn deep_value<Ch: Challenger>(&mut self, challenger: &mut Ch) -> Gf128 {
        let v = self.proof.ood_values[self.deep];
        self.deep += 1;
        challenger.observe_f128(v);
        v
    }

    fn message<Ch: Challenger>(&mut self, challenger: &mut Ch) -> SumcheckMessage {
        let msg = self.proof.sumcheck_transcript[self.tx];
        self.tx += 1;
        challenger.observe_f128(msg.u_0);
        challenger.observe_f128(msg.u_2);
        msg
    }
}

/// A level's DEEP samples, verifier side: the points, then the answers.
fn verify_samples<Ch: Challenger>(
    challenger: &mut Ch,
    cursor: &mut Cursor<'_>,
    vars: usize,
    folds: usize,
    count: usize,
) -> Option<DeepClaims> {
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        points.push(challenger.try_sample_f128_vec(vars)?);
    }
    let values = (0..count).map(|_| cursor.deep_value(challenger)).collect();
    Some(DeepClaims {
        points,
        values,
        folds,
    })
}

/// A level's fold rounds, verifier side: the slopes, the proof of work, the
/// challenge, the next sumcheck message; the claims follow the challenge.
/// Returns the level's challenges.
#[allow(clippy::too_many_arguments)]
fn verify_folds<Ch: Challenger>(
    challenger: &mut Ch,
    cursor: &mut Cursor<'_>,
    bits: u32,
    claims: &mut DeepClaims,
    t_r: &mut Gf128,
    running_quad: &mut RoundQuad,
    ris: &mut Vec<Gf128>,
) -> Option<Vec<Gf128>> {
    let mut level_rs = Vec::with_capacity(claims.folds);
    for j in 0..claims.folds {
        let slopes: Vec<Gf128> = (0..claims.values.len())
            .map(|_| cursor.deep_value(challenger))
            .collect();
        if bits > 0 {
            let nonce = cursor.proof.fold_grinding_nonces[cursor.fold_nonce];
            cursor.fold_nonce += 1;
            if !challenger.verify_pow(nonce, bits) {
                return None;
            }
        }
        let ri = challenger.try_sample_f128()?;
        *t_r = running_quad.eval(ri);
        let msg = cursor.message(challenger);
        *running_quad = RoundQuad::from_msg(msg, *t_r);
        for ((v, p), &s) in claims.values.iter_mut().zip(&claims.points).zip(&slopes) {
            *v += s * (ri + p[j]);
        }
        ris.push(ri);
        level_rs.push(ri);
    }
    Some(level_rs)
}

/// Verifier of [`recursive_prover_with_basis_beep`]. `eval_b_residual` is
/// called once, as in [`super::recursive_verifier_with_basis_succinct`]:
/// with all fold challenges and `yr_log_n`, it returns `b` at the residual
/// for every `yr` position.
pub fn recursive_verifier_with_basis_succinct_beep<Ch, F>(
    config: &VerifierConfig,
    proof: &LigeritoProof,
    log_n: usize,
    target: Gf128,
    expected_initial_root: &Hash,
    eval_b_residual: F,
    challenger: &mut Ch,
) -> bool
where
    Ch: Challenger,
    F: Fn(&[Gf128], usize) -> Vec<Gf128>,
{
    verify_beep(
        config,
        proof,
        log_n,
        target,
        expected_initial_root,
        eval_b_residual,
        challenger,
    )
    .unwrap_or(false)
}

fn verify_beep<Ch, F>(
    config: &VerifierConfig,
    proof: &LigeritoProof,
    log_n: usize,
    target: Gf128,
    expected_initial_root: &Hash,
    eval_b_residual: F,
    challenger: &mut Ch,
) -> Option<bool>
where
    Ch: Challenger,
    F: Fn(&[Gf128], usize) -> Vec<Gf128>,
{
    let r = config.recursive_steps;
    let initial_k = config.initial_k;
    if r < 1
        || config.recursive_ks.len() != r
        || config.log_inv_rates.len() != r + 1
        || config.ood_samples.len() != r + 1
        || config.queries.len() != r + 1
        || config.grinding_bits.len() != r + 1
        || config.ood_samples.contains(&0)
        || initial_k + config.recursive_ks.iter().sum::<usize>() > log_n
    {
        return Some(false);
    }
    if &proof.initial_root != expected_initial_root {
        return Some(false);
    }
    let shape_ok = proof.ood_values.len() == deep_value_count(config)?
        && proof.fold_grinding_nonces.len() == fold_nonce_count(config)?
        && proof.sumcheck_transcript.len() == sumcheck_message_count(config)?
        && proof.grinding_nonces.len() == r + 1
        && proof.recursive_roots.len() == r
        && proof.recursive_proofs.len() == r - 1;
    if !shape_ok {
        return Some(false);
    }
    let fold_bits = |lvl: usize| config.fold_grinding_bits.get(lvl).copied().unwrap_or(0) as u32;

    challenger.observe_label(BEEP_LABEL);
    challenger.observe_f128(target);
    challenger.observe_bytes(&proof.initial_root);

    let mut cursor = Cursor {
        proof,
        deep: 0,
        tx: 0,
        fold_nonce: 0,
    };
    let mut claims = verify_samples(
        challenger,
        &mut cursor,
        log_n,
        initial_k,
        config.ood_samples[0],
    )?;
    let mut t_r = target;
    let start_msg = cursor.message(challenger);
    let mut running_quad = RoundQuad::from_msg(start_msg, t_r);

    // `β·Π eq(z_b, r_b)·eq(z_tail, ·)` bases at the residual (the carried
    // DEEP claims), as Flock's OOD bases.
    struct EqCtx {
        z: Vec<Gf128>,
        ris_start: usize,
        beta: Gf128,
    }
    struct LevelCtx {
        log_msg_cols: usize,
        queries: Vec<usize>,
        alpha: Vec<Gf128>,
        ris_start: usize,
        beta: Gf128,
    }
    let mut eq_ctxs: Vec<EqCtx> = Vec::new();
    let mut level_ctxs: Vec<LevelCtx> = Vec::new();
    let mut ris: Vec<Gf128> = Vec::with_capacity(log_n);

    let mut level_rs = verify_folds(
        challenger,
        &mut cursor,
        fold_bits(0),
        &mut claims,
        &mut t_r,
        &mut running_quad,
        &mut ris,
    )?;
    let mut n_current = log_n - initial_k;
    let mut prev_root = proof.initial_root;
    let mut prev_lanes_log = initial_k;
    let mut prev_log_inv_rate = config.log_inv_rates[0];

    for level in 1..=r {
        let k_level = config.recursive_ks[level - 1];
        let root = proof.recursive_roots[level - 1];
        challenger.observe_bytes(&root);
        let mut next_claims = verify_samples(
            challenger,
            &mut cursor,
            n_current,
            k_level,
            config.ood_samples[level],
        )?;
        if !challenger.verify_pow(
            proof.grinding_nonces[level - 1],
            config.grinding_bits[level - 1] as u32,
        ) {
            return Some(false);
        }
        let prev_block_len = 1usize << (n_current + prev_log_inv_rate);
        let queries =
            try_sample_distinct_queries(challenger, prev_block_len, config.queries[level - 1])?;
        let alpha = challenger.try_sample_f128_vec(ceil_log2(config.queries[level - 1]))?;
        let gammas = challenger.try_sample_f128_vec(claims.points.len())?;
        let opening = if level == 1 {
            &proof.initial_proof
        } else {
            &proof.recursive_proofs[level - 2]
        };
        if !verify_level_opens(
            &prev_root,
            prev_block_len,
            &queries,
            &opening.opened_rows,
            1usize << prev_lanes_log,
            &opening.merkle_proof,
            config.merkle_hash,
        ) {
            return Some(false);
        }
        let enforced =
            induce_sumcheck_enforced_sum(&opening.opened_rows, &level_rs, &queries, &alpha)
                + claims.batched_value(&gammas);
        let intro = cursor.message(challenger);
        let intro_quad = RoundQuad::from_msg(intro, enforced);
        let beta = challenger.try_sample_f128()?;
        running_quad = RoundQuad::fold(&running_quad, &intro_quad, beta);
        t_r += beta * enforced;
        level_ctxs.push(LevelCtx {
            log_msg_cols: n_current,
            queries,
            alpha,
            ris_start: ris.len(),
            beta,
        });
        for (tail, &g) in claims.tails().into_iter().zip(&gammas) {
            eq_ctxs.push(EqCtx {
                z: tail.to_vec(),
                ris_start: ris.len(),
                beta: beta * g,
            });
        }

        level_rs = verify_folds(
            challenger,
            &mut cursor,
            fold_bits(level),
            &mut next_claims,
            &mut t_r,
            &mut running_quad,
            &mut ris,
        )?;
        claims = next_claims;
        n_current -= k_level;
        prev_root = root;
        prev_lanes_log = k_level;
        prev_log_inv_rate = config.log_inv_rates[level];
    }
    if cursor.tx != proof.sumcheck_transcript.len()
        || cursor.deep != proof.ood_values.len()
        || cursor.fold_nonce != proof.fold_grinding_nonces.len()
    {
        return Some(false);
    }

    // The final message: its DEEP claims, the last queries, the residual.
    let yr = &proof.final_proof.yr;
    let yr_log_n = n_current;
    if yr.len() != 1usize << yr_log_n {
        return Some(false);
    }
    for &v in yr {
        challenger.observe_f128(v);
    }
    for (tail, &value) in claims.tails().into_iter().zip(&claims.values) {
        if mle_at(yr, tail) != value {
            return Some(false);
        }
    }
    if !challenger.verify_pow(proof.grinding_nonces[r], config.grinding_bits[r] as u32) {
        return Some(false);
    }
    let prev_block_len = 1usize << (n_current + prev_log_inv_rate);
    let queries_last = try_sample_distinct_queries(challenger, prev_block_len, config.queries[r])?;
    let alpha_last = challenger.try_sample_f128_vec(ceil_log2(config.queries[r]))?;
    if !verify_level_opens(
        &prev_root,
        prev_block_len,
        &queries_last,
        &proof.final_proof.opened_rows,
        1usize << prev_lanes_log,
        &proof.final_proof.merkle_proof,
        config.merkle_hash,
    ) {
        return Some(false);
    }
    let enforced_last = induce_sumcheck_enforced_sum(
        &proof.final_proof.opened_rows,
        &level_rs,
        &queries_last,
        &alpha_last,
    );
    let beta_last = challenger.try_sample_f128()?;
    t_r += beta_last * enforced_last;
    level_ctxs.push(LevelCtx {
        log_msg_cols: n_current,
        queries: queries_last,
        alpha: alpha_last,
        ris_start: ris.len(),
        beta: beta_last,
    });

    let yr_len = yr.len();
    let mut combined = eval_b_residual(&ris, yr_log_n);
    if combined.len() != yr_len {
        return Some(false);
    }
    for ctx in &level_ctxs {
        let folded = ctx.log_msg_cols.checked_sub(yr_log_n)?;
        let window = ris.get(ctx.ris_start..ctx.ris_start + folded)?;
        let sks_vks = eval_sk_at_vks(ctx.log_msg_cols);
        let residual = induce_sumcheck_evaluate_at_residual(
            ctx.log_msg_cols,
            &sks_vks,
            &ctx.queries,
            &ctx.alpha,
            window,
            yr_log_n,
        );
        if residual.len() != yr_len {
            return Some(false);
        }
        for (slot, v) in combined.iter_mut().zip(residual) {
            *slot += ctx.beta * v;
        }
    }
    for ctx in &eq_ctxs {
        let folded = ctx.z.len().checked_sub(yr_log_n)?;
        let window = ris.get(ctx.ris_start..ctx.ris_start + folded)?;
        let mut scalar = ctx.beta;
        for (&z, &r) in ctx.z.iter().zip(window) {
            scalar *= Gf128::ONE + z + r;
        }
        for (slot, e) in combined.iter_mut().zip(build_eq_table(&ctx.z[folded..])) {
            *slot += scalar * e;
        }
    }
    let inner = yr
        .iter()
        .zip(&combined)
        .fold(Gf128::ZERO, |acc, (&y, &c)| acc + y * c);
    Some(inner == t_r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::challenger::FsChallenger;
    use crate::pcs::commit::{PcsParams, commit};

    fn rng_vec(seed: u64, len: usize) -> Vec<Gf128> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let lo = s;
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                Gf128::new(lo, s)
            })
            .collect()
    }

    #[test]
    fn partial_evals_match_direct_evaluation() {
        for (n, k, m) in [
            (4, 2, 3),
            (12, 4, 5),
            (15, 3, 6),
            (16, 4, 2),
            (9, 9, 2),
            (14, 0, 3),
        ] {
            let f = rng_vec(n as u64 * 31 + k as u64, 1 << n);
            let points: Vec<Vec<Gf128>> = (0..m).map(|i| rng_vec(1000 + i as u64, n)).collect();
            let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[k..]).collect();
            let lanes = deep_partial_evals(&f, k, &tails);
            for (w, p) in lanes.iter().zip(&points) {
                assert_eq!(mle_at(w, &p[..k]), mle_at(&f, p), "n={n} k={k}");
            }
        }
    }

    #[test]
    fn eq_claims_match_dense_tables() {
        for n in [3usize, 10, 14, 16] {
            let mut basis = rng_vec(7 + n as u64, 1 << n);
            let points: Vec<Vec<Gf128>> = (0..4).map(|i| rng_vec(50 + i, n)).collect();
            let gammas = rng_vec(99, 4);
            let mut expected = basis.clone();
            for (p, &g) in points.iter().zip(&gammas) {
                for (e, v) in expected.iter_mut().zip(build_eq_table(p)) {
                    *e += g * v;
                }
            }
            let refs: Vec<&[Gf128]> = points.iter().map(Vec::as_slice).collect();
            add_eq_claims(&mut basis, &refs, &gammas);
            assert_eq!(basis, expected);
        }
    }

    /// A BEEP ladder small enough for a test: `m` bits, its BEEP solution.
    fn test_ladder(m: usize, target: usize) -> LigeritoSecurityConfig {
        beep_ladder(m, 1, 4, 3, 5, target, 8, "sha256").expect("BEEP ladder")
    }

    fn prove_and_verify(m: usize, target: usize, tamper: impl Fn(&mut LigeritoProof)) -> bool {
        let security = test_ladder(m, target);
        let (prover, verifier) = security.to_prover_verifier_configs().unwrap();
        let log_n = m - 7;
        let witness = rng_vec(m as u64, 1 << log_n);
        let basis = rng_vec(m as u64 + 1, 1 << log_n);
        let target_value = witness
            .iter()
            .zip(&basis)
            .fold(Gf128::ZERO, |a, (&f, &b)| a + f * b);
        let params = PcsParams {
            m,
            log_inv_rate: security.levels[0].log_inv_rate,
            log_batch_size: security.initial_k,
            profile: LigeritoProfile::Fast,
            merkle_hash: HashKind::Sha256,
        };
        let (_, data) = commit(&witness, &params);
        let mut pc = FsChallenger::new(b"beep-test");
        let mut proof = recursive_prover_with_basis_beep(
            &prover,
            &witness[..],
            basis.clone(),
            target_value,
            &data.codeword,
            &data.merkle_tree,
            None,
            &mut pc,
        );
        tamper(&mut proof);
        let mut vc = FsChallenger::new(b"beep-test");
        let root = *data.merkle_tree.last().unwrap();
        recursive_verifier_with_basis_succinct_beep(
            &verifier,
            &proof,
            log_n,
            target_value,
            &root,
            |ris, yr_log_n| {
                let partial = partial_eval_lsb(&basis, ris);
                assert_eq!(partial.len(), 1 << yr_log_n);
                partial
            },
            &mut vc,
        )
    }

    #[test]
    fn honest_proofs_verify() {
        for m in [20usize, 21, 23] {
            assert!(prove_and_verify(m, 100, |_| {}), "m = {m}");
        }
    }

    #[test]
    fn tampered_proofs_are_rejected() {
        let m = 20;
        let flip = |v: &mut Gf128| *v += Gf128::ONE;
        assert!(
            !prove_and_verify(m, 100, |p| flip(&mut p.ood_values[0])),
            "first DEEP answer"
        );
        assert!(
            !prove_and_verify(m, 100, |p| {
                let i = p.ood_values.len() / 2;
                flip(&mut p.ood_values[i]);
            }),
            "a slope"
        );
        assert!(
            !prove_and_verify(m, 100, |p| {
                let i = p.ood_values.len() - 1;
                flip(&mut p.ood_values[i]);
            }),
            "the last slope"
        );
        assert!(
            !prove_and_verify(m, 100, |p| flip(&mut p.final_proof.yr[0])),
            "yr"
        );
        assert!(
            !prove_and_verify(m, 100, |p| flip(&mut p.sumcheck_transcript[1].u_2)),
            "a round"
        );
        assert!(
            !prove_and_verify(m, 100, |p| flip(&mut p.initial_proof.opened_rows[0][0])),
            "a row"
        );
        assert!(
            !prove_and_verify(m, 100, |p| {
                p.ood_values.pop();
            }),
            "a missing value"
        );
    }

    /// Consistent DEEP values for another message: the final check on `yr`
    /// (or the residual) catches a prover whose `yr` does not match them.
    #[test]
    fn yr_must_match_the_carried_claims() {
        // Replace yr by another vector with the same inner product against
        // a random direction: the DEEP check on yr must still reject.
        assert!(!prove_and_verify(20, 100, |p| {
            let n = p.final_proof.yr.len();
            p.final_proof.yr.swap(0, n - 1);
        }));
    }

    #[test]
    fn ladders_validate_and_take_few_points() {
        for m in 20..=35 {
            let cfg = beep_ladder(m, 1, 4, 3, 5, 100, 16, "blake3").expect("ladder");
            cfg.validate().unwrap();
            for (i, level) in cfg.levels.iter().enumerate() {
                let bits = beep_level_bits_of(level, 128.0).unwrap();
                assert!(bits.sample_bits >= 100.0, "m={m} L{i}");
                assert!(bits.fold_bits + level.fold_grinding_bits as f64 >= 100.0 - 1e-9);
                assert!(
                    level.ood_samples <= 7,
                    "m={m} L{i}: {} points",
                    level.ood_samples
                );
            }
            let (p, v) = cfg.to_prover_verifier_configs().unwrap();
            assert_eq!(p.ood_samples, v.ood_samples);
        }
        // 128 bits over GF(2^128): the fold rounds need grinding.
        let cfg = beep_ladder(28, 1, 4, 3, 5, 128, 16, "blake3").expect("128-bit ladder");
        assert!(cfg.levels.iter().all(|l| l.fold_grinding_bits > 0));
    }

    /// The accounting at one point, against the formula written out.
    #[test]
    fn level_bits_match_the_theorem_at_one_point() {
        // L0 of m = 28: rate 1/2, 2^17 columns, 4 folds, eta 0.001, 6 points,
        // no fold grinding, target 100: B = 2^28.
        let bits = beep_level_bits(1, 17, 4, 0.001, 6, 0, 169, 100, 128.0);
        assert_eq!(bits.fold_bits, 100.0);
        let n = 2f64.powi(18);
        let big_n = 1.0 + (1.0 - 0.5f64.sqrt() - 0.001) * n;
        let l = beep_list_size(1, 17, 0.001);
        let a = f64::from(bits.threshold_log);
        let b = 2f64.powi(28);
        let mut total = 0.0f64;
        for j in 1..=4usize {
            let tm1 = b - (4 - j) as f64 * (a.exp2() - 1.0);
            let t = tm1 + 1.0;
            let eps = (2f64.powi(128) * l).powi(3) * ((4 - j + 17) as f64 / 2f64.powi(128)).powi(6)
                / (t * tm1 * (t - big_n));
            total += eps * (2f64.powi(128) / a.exp2()).powi(j as i32 - 1);
        }
        total += l * l * (21.0 / 2f64.powi(128)).powi(6) / 2.0;
        assert!(
            (bits.sample_bits + total.log2()).abs() < 1e-6,
            "{} vs {}",
            bits.sample_bits,
            -total.log2()
        );
    }
}

#[cfg(test)]
mod print_ladders {
    use super::*;

    /// `cargo test --release -p flock-core --lib print_beep_ladders -- --ignored --nocapture`
    ///
    /// Also prints one `LEVEL` line per level of the ladders at rates 1/2
    /// and 1/8 and `m = 20..=35`, for an independent check of the bits.
    #[test]
    #[ignore]
    fn print_beep_ladders() {
        for r0 in [1usize, 3] {
            for m in 20usize..=35 {
                let cfg = beep_ladder(m, r0, 4, 3, 5, 100, 16, "blake3").unwrap();
                for (l, lv) in cfg.levels.iter().enumerate() {
                    println!(
                        "LEVEL r0={r0} m={m} level={l} d={} k={} rate={} points={} g={} eta={} Q={} qgrind={} target={}",
                        lv.log_msg_cols,
                        lv.log_num_interleaved,
                        lv.log_inv_rate,
                        lv.ood_samples,
                        lv.fold_grinding_bits,
                        lv.eta.unwrap(),
                        lv.queries,
                        lv.grinding_bits,
                        lv.target_security_bits,
                    );
                }
            }
        }
        for m in [20usize, 22, 24, 26, 28, 30, 32, 35] {
            let cfg = beep_ladder(m, 1, 4, 3, 5, 100, 16, "blake3").unwrap();
            let (_, v) = cfg.to_prover_verifier_configs().unwrap();
            let mut line = format!("m={m:2} values={:3} |", deep_value_count(&v).unwrap());
            for lv in &cfg.levels {
                let b = beep_level_bits_of(lv, 128.0).unwrap();
                line += &format!(
                    " d{} k{} r{} m{} g{} eta{} Q{} (s{:.1} f{:.1} a{}) |",
                    lv.log_msg_cols,
                    lv.log_num_interleaved,
                    lv.log_inv_rate,
                    lv.ood_samples,
                    lv.fold_grinding_bits,
                    lv.eta.unwrap(),
                    lv.queries,
                    b.sample_bits,
                    b.fold_bits,
                    b.threshold_log,
                );
            }
            println!("{line}");
        }
    }
}

#[cfg(test)]
mod kernel_bench {
    use super::*;

    fn rng_vec(seed: u64, len: usize) -> Vec<Gf128> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let lo = s;
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                Gf128::new(lo, s)
            })
            .collect()
    }

    /// Inside a 6-thread pool (BitZ's prover pool on this machine): the
    /// kernels on that pool against a hop to [`crate::all_core_pool`].
    /// `cargo test --release -p flock-core --lib bench_pool_hop -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_pool_hop() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(6)
            .build()
            .unwrap();
        let wide = crate::all_core_pool();
        for (log_n, k, m) in [
            (15usize, 3usize, 5usize),
            (17, 3, 5),
            (18, 4, 6),
            (19, 4, 6),
            (20, 4, 6),
            (21, 4, 6),
        ] {
            let f = rng_vec(1, 1 << log_n);
            let points: Vec<Vec<Gf128>> = (0..m).map(|i| rng_vec(10 + i as u64, log_n)).collect();
            let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[k..]).collect();
            let full: Vec<&[Gf128]> = points.iter().map(|p| &p[..]).collect();
            let gammas = rng_vec(99, m);
            let mut basis = rng_vec(5, 1 << log_n);
            let mut best = [f64::INFINITY; 4];
            pool.install(|| {
                let mut samples = [const { Vec::new() }; 4];
                for _ in 0..40 {
                    let t = std::time::Instant::now();
                    std::hint::black_box(deep_partial_evals_with(&f, k, &tails, DEEP_LO_VARS));
                    samples[0].push(t.elapsed().as_secs_f64() * 1e3);
                    let t = std::time::Instant::now();
                    std::hint::black_box(
                        wide.install(|| deep_partial_evals_with(&f, k, &tails, DEEP_LO_VARS)),
                    );
                    samples[1].push(t.elapsed().as_secs_f64() * 1e3);
                    let t = std::time::Instant::now();
                    add_eq_claims_with(&mut basis, &full, &gammas, ADD_LO_VARS);
                    samples[2].push(t.elapsed().as_secs_f64() * 1e3);
                    let t = std::time::Instant::now();
                    wide.install(|| add_eq_claims_with(&mut basis, &full, &gammas, ADD_LO_VARS));
                    samples[3].push(t.elapsed().as_secs_f64() * 1e3);
                }
                for (b, v) in best.iter_mut().zip(samples.iter_mut()) {
                    v.sort_by(f64::total_cmp);
                    *b = v[v.len() / 2];
                }
            });
            println!(
                "log_n={log_n:2} k={k} m={m} (median): deep 6 threads {:.3} ms, all cores {:.3} ms | add 6 threads {:.3} ms, all cores {:.3} ms",
                best[0], best[1], best[2], best[3]
            );
        }
    }

    /// `cargo test --release -p flock-core --lib bench_deep_kernels -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_deep_kernels() {
        let lo_settings = [6usize, 7, 8, 9];
        let add_settings = [8usize, 9, 10, 11];
        for (log_n, k, m) in [
            (19usize, 4usize, 6usize),
            (21, 4, 6),
            (23, 4, 6),
            (15, 3, 5),
        ] {
            let f = rng_vec(1, 1 << log_n);
            let points: Vec<Vec<Gf128>> = (0..m).map(|i| rng_vec(10 + i as u64, log_n)).collect();
            let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[k..]).collect();
            let full: Vec<&[Gf128]> = points.iter().map(|p| &p[..]).collect();
            let gammas = rng_vec(99, m);
            let mut basis = rng_vec(5, 1 << log_n);
            let mut best = vec![f64::INFINITY; lo_settings.len()];
            let mut best_add = vec![f64::INFINITY; add_settings.len()];
            for _ in 0..40 {
                for (b, &lo) in best.iter_mut().zip(&lo_settings) {
                    let t = std::time::Instant::now();
                    std::hint::black_box(deep_partial_evals_with(&f, k, &tails, lo));
                    *b = b.min(t.elapsed().as_secs_f64() * 1e3);
                }
                for (b, &lo) in best_add.iter_mut().zip(&add_settings) {
                    let t = std::time::Instant::now();
                    add_eq_claims_with(&mut basis, &full, &gammas, lo);
                    *b = b.min(t.elapsed().as_secs_f64() * 1e3);
                }
            }
            let fmt = |v: &[f64], s: &[usize]| {
                v.iter()
                    .zip(s)
                    .map(|(t, lo)| format!("{lo}:{t:.3}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            println!(
                "log_n={log_n} k={k} m={m}: deep_partial_evals [{}] ms, add_eq_claims [{}] ms",
                fmt(&best, &lo_settings),
                fmt(&best_add, &add_settings)
            );
        }
    }
}
