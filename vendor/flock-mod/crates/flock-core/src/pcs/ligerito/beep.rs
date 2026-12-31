//! BEEP-Ligerito: Ligerito's basis opening with the BEEP fold, DEEP samples
//! made once per level.
//!
//! This is the construction of the BEEP paper (Construction "BEEP" and
//! Construction "Code switching and BEEP folding", Theorems
//! `t:beep_soundness` and `t:beep_codeswitch`; these labels and the ones
//! below are those of the paper's source), on the recursion of
//! [`super::recursive_prover_with_basis`]: the same commitments, lane folds
//! (sumcheck rounds), query-induced bases, glue and final residual check.
//! What changes is how a level's folds are made sound.
//!
//! Flock's Johnson ladder makes each fold sound by mutual correlated
//! agreement (MCA) of the folded code, which costs a fold-challenge grind
//! that grows as the slack `η` to the Johnson radius shrinks, and it binds
//! each recursive commitment with out-of-domain samples. Here every level
//! instead starts with DEEP samples, made once and used by the level's
//! folds, each fold using only the points it needs (the later folds of a
//! level need more points than the first ones, see Remark
//! `r:beep_thresholds` of the paper):
//!
//! 1. Right after the level's commitment (for level 0, right after the
//!    opening's target and root) the verifier draws `m_k` points
//!    `z_1, …, z_{m_k} ∈ F^μ` (`μ` the level message's variable count), and
//!    the prover answers `b_i = MLE(f)(z_i)` for the first `m_1` of them.
//!    Level 0's samples can also be the caller's, made right after the
//!    commitment and before the claim that is opened exists
//!    ([`EarlyClaim`]): they then bind the commitment as well.
//! 2. Fold `j` of the level's `k` uses the first `m_j` points
//!    (`m_1 ≤ … ≤ m_k`, the level's `deep_points`). Next to the sumcheck
//!    message, the prover sends for each point `i` the slope
//!    `s_i = p_i(1) − p_i(0)` of the line `p_i(X) = MLE(f)(X, z_{i,j+1..})`,
//!    where `X` is the variable the round folds and `f` the running message.
//!    For a point already in the chain the claim `p_i(z_{i,j}) = b_i` fixes
//!    `p_i(0) = b_i + z_{i,j}·s_i` (the link check), so the slope is the
//!    part of the paper's pair `(b_{j,1}, b_{j,2})` that the check does not
//!    determine, and the new claim is `b_i ← p_i(α) = b_i + s_i·(α + z_{i,j})`
//!    (no division, for every `z`). A point that enters at fold `j` has no
//!    claim yet: the prover sends `p_i(0)` before its slope, and its claim
//!    starts at `p_i(α) = p_i(0) + s_i·α`. After the folds the claims are
//!    `MLE(f')(z_i^tail) = b_i` on the folded message `f'`, at the
//!    coordinates of `z_i` no round folded, for all `m_k` points.
//! 3. At the next code switch these `m_k` claims are batched (fresh `γ_i`)
//!    with the query claims into the single basis the level introduces, so
//!    they cost no pass of their own. At the last level they are checked on
//!    `yr`, which the verifier receives in the clear.
//!
//! The points of a level are not batched with anything before its folds:
//! the paper's code switch keeps the claim of its new sample apart from the
//! batched claims, which leaves the batching error with no list size
//! (Theorem `t:beep_codeswitch`, `κ'_3`). Here the batching is the one of
//! Flock's recursion, in two steps: `α` and the `γ_i`, drawn with the
//! queries, and `β`, drawn after the introduce message (errors
//! `⌈log₂ Q⌉/|F|` and `1/|F|` in place of the paper's single `1/|F|`, see
//! [`query_round_bits`]).
//!
//! The chain of zero evaders with `m_j` points at fold `j` is the paper's
//! multilinear chain with the `m_j` allowed to differ (Definition
//! `d:evader_chain` does not ask them to be equal), so the two theorems
//! apply to it as they are, with `m_0 = m_1` points in the code switch's
//! binding term. A level sends
//! `m_1 + Σ_j (2m_j − m_{j−1}) = m_1 + … + m_k + m_k` DEEP values, against
//! `(k+1)·m_k` when every fold uses all the points. The prover still
//! evaluates the level's message at all `m_k` points in its one pass over
//! it (a pass is bound by reading the message, and a pass of its own for a
//! point that enters later costs several times what the point costs in the
//! first one), so its work does not change.
//!
//! # Soundness accounting
//!
//! See [`beep_level_bits`]. Per level with code `C` (rate `ρ`, length `n`,
//! dimension `2^d`), `k` folds, `m_j` points at fold `j` over a field of `q`
//! elements and slack `η` (`δ = 1 − √ρ − η`, Johnson list size
//! `L ≤ 1/(2η√((2^d−1)/n))`):
//!
//! * the round with the samples has error
//!   `L²((k+d)/q)^{m_1}/2 + Σ_j ε_j / p_j^{j−1}` with
//!   `ε_j = (qL)³((k−j+d)/q)^{m_j} / (t_j(t_j−1)(t_j−N))`, `N = max(2, 1+δn)`;
//! * fold round `i` has error `(t_i − 1)/q + Σ_{j>i}(⌈p_j q⌉ − 1)/q`,
//!   before its proof of work;
//! * the queries of the level, with the batching challenges drawn in the
//!   same round, have error `(√ρ + η)^Q + (⌈log₂ Q⌉ + 1)/q`, before theirs
//!   ([`query_round_bits`]).
//!
//! The thresholds `t_j` and `p_j` belong to the analysis only: the protocol
//! is the same for all of them. [`beep_level_bits`] takes `p_j = 2^{a_j}/q`
//! for `j ≥ 2` and `t_i − 1 = 2^{e} − Σ_{j>i}(2^{a_j} − 1)` with `2^{e−log q}`
//! the fold budget (`e = log q − target + fold_grinding`), so that every fold
//! round has error exactly `2^{−(target − fold_grinding)}`, and it picks the
//! exponents `a_j` that make the sampling error smallest (the best exponent
//! shared by all the folds, then each fold's own by coordinate descent).
//! [`beep_ladder`] picks, per level, the slack, the fold grinding and the
//! points of each fold with the fewest DEEP values ([`shared_fold_points`],
//! [`refine_fold_points`]).
//!
//! For [`beep_prs_ladder`], replace the Johnson list and radius by
//! `L = prs::WIDTH` and `δ = prs::radius(...)/n` throughout, including
//! the query miss term `(1−δ)^Q`. These bounds are conditional on good
//! public projection weights. See [`prs`] for the setup assumption.
//!
//! # Proof
//!
//! A [`LigeritoProof`]: `ood_values` holds the DEEP values in transcript
//! order (level 0's `m_1` answers, then for each of its folds a slope per
//! point already in the chain and a value and a slope per point that
//! enters, then level 1's answers, …), `Σ_ℓ (m_{ℓ,1} + … + m_{ℓ,k} + m_{ℓ,k})`
//! values in all ([`deep_value_count`]); with an [`EarlyClaim`] level 0's
//! answers are the caller's and are not among them. A proof may also carry
//! none of them, for a verifier whose challenger holds the prover's
//! messages and hands them over as they are due
//! ([`Challenger::receive_f128`]): a transcript that stores every message
//! of the prover has no use for a second copy.

use super::*;
use crate::field::Gf128Product;
#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "aes"))))]
use ::field::{Gf128PreparedAcc, PreparedGf128Mul};
use rayon::prelude::*;

/// The opening's first observation (the target and the root follow).
pub const BEEP_LABEL: &[u8] = b"flock-ligerito-beep-v1";

/// `analysis_version` of the ladders [`beep_ladder`] builds.
pub const BEEP_ANALYSIS: &str = "beep_samples_once_multilinear_chain_v2_points_per_fold";

/// Pins the code, public coins, and decoding bound for a projected ladder.
pub const PRS_ANALYSIS: &str = "beep_v2_prs_ec_w8_f128_gz45_v1";

/// Slacks `η` the solver tries at every level, largest first.
pub const BEEP_ETAS: &[f64] = &[0.05, 0.02, 0.01, 0.005, 0.002, 0.001, 0.0005];

/// Most DEEP points a fold may use.
pub const BEEP_MAX_POINTS: usize = 64;

/// Most folds a level may have for [`shared_fold_points`] to try three
/// point counts per fold (`3^k` schedules per threshold, two above it) and
/// for [`refine_fold_points`] to try every set of folds (sets of at most
/// two above it).
const SCHEDULE_FULL_SEARCH_FOLDS: usize = 6;

/// Fold grinding the solver may add on top of the least feasible one to
/// save DEEP values. A fold round's proof of work is a sequential search
/// below 12 bits, on the prover's critical path; measured on an Apple M5
/// Pro it takes about 0.65 µs up to 3 bits, 0.84 µs at 4, 1.9 µs at 6 and
/// 6.2 µs at 8. Four bits keep every fold round under a microsecond; the
/// seven or eight bits that would save one more DEEP value per level
/// (32 bytes of proof) would cost about 6 µs per fold round.
pub const BEEP_EXTRA_FOLD_GRINDING: usize = 4;

// ===================================================================
// Soundness accounting
// ===================================================================

/// The errors of one level of a BEEP ladder, as `−log₂`.
#[derive(Clone, Debug, PartialEq)]
pub struct BeepLevelBits {
    /// For PRS this is the window width. For RS use the Johnson list size
    /// bound `1/(2η√((2^d − 1)/n))`, rounded up by omitting the floor.
    pub list_size: f64,
    /// Number of correctable errors `δ·n` (for RS, `δ = 1 − √ρ − η`).
    pub delta_n: f64,
    /// The round with the DEEP samples (`κ'_1` of `t:beep_codeswitch`). At
    /// level 0 its term `L²ε_0/2` is the binding of the commitment when the
    /// level's samples are made ahead of the opening ([`EarlyClaim`]);
    /// `t:beep_soundness` does not need it otherwise, and it is kept.
    pub sample_bits: f64,
    /// Each fold round, before its proof of work.
    pub fold_bits: f64,
    /// The exponents `a_j` of the thresholds `p_j = 2^{a_j}/|F|` of folds
    /// `j = 2, …, k` (see [`beep_level_bits`]).
    pub thresholds: Vec<u32>,
    /// The round with the level's queries and the batching challenges drawn
    /// with them, before its proof of work ([`query_round_bits`]).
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

/// `−log₂` of the error of the round with a level's `queries` queries,
/// before its proof of work: `(√ρ + η)^Q + (⌈log₂ Q⌉ + 1)/q`.
///
/// The first term is `κ'_2` of `t:beep_codeswitch`. The second is the
/// batching of the code switch (its `κ'_3`), which the verifier does with
/// challenges it draws together with the queries, with no prover message in
/// between: `α ∈ F^{⌈log₂ Q⌉}` for the query claims (coefficients
/// `eq(α, i)`) and one `γ_i` per DEEP claim, so the batched claim is wrong
/// for a multilinear polynomial of degree `max(⌈log₂ Q⌉, 1)` in them. At the
/// last level `β` is drawn with them too (one more degree, counted here for
/// every level); elsewhere `β` follows the introduce message and is a round
/// of its own, with error `1/q` and no proof of work, so no target above
/// `log₂ q` can be reached.
pub fn query_round_bits(log_inv_rate: usize, eta: f64, queries: usize, log_q: f64) -> f64 {
    query_bits(paper_per_query_bits(log_inv_rate, eta), queries, log_q)
}

fn query_bits(per_query: f64, queries: usize, log_q: f64) -> f64 {
    let miss = -(queries as f64) * per_query;
    let batching = ((ceil_log2(queries) + 1) as f64).log2() - log_q;
    -log2_sum_exp2(&[miss, batching])
}

/// The DEEP points of each fold of a level with `folds` folds that draws
/// `drawn` points (its `ood_samples`): `schedule` when it is one (`folds`
/// entries, `1 ≤ m_1 ≤ … ≤ m_k = drawn`), all `drawn` points at every fold
/// when it is empty, `None` otherwise.
pub fn fold_points(schedule: &[usize], folds: usize, drawn: usize) -> Option<Vec<usize>> {
    if folds == 0 || drawn == 0 {
        return None;
    }
    if schedule.is_empty() {
        return Some(vec![drawn; folds]);
    }
    let valid = schedule.len() == folds
        && schedule[0] >= 1
        && schedule.windows(2).all(|w| w[0] <= w[1])
        && schedule[folds - 1] == drawn;
    valid.then(|| schedule.to_vec())
}

/// The DEEP values a level whose folds use `points` sends: `m_1` answers,
/// then `2m_j − m_{j−1}` in fold `j` (a slope per point already in the
/// chain, a value and a slope per point that enters): `m_1 + … + m_k + m_k`.
pub fn level_deep_values(points: &[usize]) -> usize {
    points.iter().sum::<usize>() + points.last().copied().unwrap_or(0)
}

/// Keep the radius used for queries and the list used for sampling together.
#[derive(Clone, Copy)]
struct Decoding {
    list: f64,
    delta_n: f64,
    per_query: f64,
    eta: Option<f64>,
}

impl Decoding {
    fn johnson(rate: usize, cols: usize, eta: f64) -> Self {
        let n = ((cols + rate) as f64).exp2();
        let rho = (-(rate as f64)).exp2();
        Self {
            list: beep_list_size(rate, cols, eta),
            delta_n: (1.0 - rho.sqrt() - eta) * n,
            per_query: paper_per_query_bits(rate, eta),
            eta: Some(eta),
        }
    }

    fn projected(rate: usize, cols: usize) -> Option<Self> {
        let delta_n = prs::radius(cols, rate)? as f64;
        let n = (1usize << (cols + rate)) as f64;
        Some(Self {
            list: prs::WIDTH as f64,
            delta_n,
            per_query: (n / (n - delta_n)).log2(),
            eta: None,
        })
    }
}

/// The parts of a level's sampling error that the points and the thresholds
/// do not change (see the module documentation).
struct SampleModel {
    folds: usize,
    d: f64,
    log_q: f64,
    log_l: f64,
    big_n: f64,
}

impl SampleModel {
    fn new(bound: Decoding, log_msg_cols: usize, folds: usize, log_q: f64) -> Self {
        Self {
            folds,
            d: log_msg_cols as f64,
            log_q,
            log_l: bound.list.log2(),
            big_n: (1.0 + bound.delta_n).max(2.0),
        }
    }

    /// `t_j − 1 = 2^budget − Σ_{i>j}(2^{a_i} − 1)`: the largest threshold
    /// that leaves fold round `j` at error `2^{budget − log q}` next to the
    /// thresholds `p_i = 2^{a_i}/q` of the later folds (`a[i − 1]` is fold
    /// `i`'s exponent; `a[0]` is unused, as `p_1 = 1`).
    fn t_minus_1(&self, j: usize, a: &[u32], budget: f64) -> f64 {
        budget.exp2()
            - a[j..]
                .iter()
                .map(|&x| f64::from(x).exp2() - 1.0)
                .sum::<f64>()
    }

    /// `log₂(ε^DEEP_j / p_j^{j−1})` for fold `j` with `m` points,
    /// `t_j − 1 = tm1` and `p_j = 2^{a_j}/q` (`p_1 = 1`).
    fn fold_term(&self, j: usize, m: usize, tm1: f64, a_j: u32) -> f64 {
        let t = tm1 + 1.0;
        let vars = (self.folds - j) as f64 + self.d;
        let eps = 3.0 * (self.log_q + self.log_l) + m as f64 * (vars.log2() - self.log_q)
            - t.log2()
            - tm1.log2()
            - (t - self.big_n).log2();
        eps + (j - 1) as f64 * (self.log_q - f64::from(a_j))
    }

    /// `log₂` of the code switch's binding term `L²((k+d)/q)^{m_0}/2`.
    fn binding_term(&self, m0: usize) -> f64 {
        2.0 * self.log_l + m0 as f64 * ((self.folds as f64 + self.d).log2() - self.log_q) - 1.0
    }

    /// `log₂` of the sampling round's error with `points[j−1]` points at
    /// fold `j` (and `m_0 = m_1`), for the thresholds of `a` and `budget`;
    /// `None` when `t_1 < N + 1` there (`t_1` is the smallest).
    fn sample_log(&self, points: &[usize], a: &[u32], budget: f64) -> Option<f64> {
        if self.t_minus_1(1, a, budget) < self.big_n {
            return None;
        }
        let mut terms: Vec<f64> = (1..=self.folds)
            .map(|j| self.fold_term(j, points[j - 1], self.t_minus_1(j, a, budget), a[j - 1]))
            .collect();
        terms.push(self.binding_term(points[0]));
        Some(log2_sum_exp2(&terms))
    }

    /// The best exponent shared by the folds `j ≥ 2` for `points`: the
    /// sampling error (log₂) and the exponents, or `None` if none fits.
    fn best_shared(&self, points: &[usize], budget: f64) -> Option<(f64, Vec<u32>)> {
        let mut a = vec![0u32; self.folds];
        let mut best: Option<(f64, Vec<u32>)> = None;
        for shared in 0..=(budget as u32) {
            a[1..].fill(shared);
            // `t_1` only shrinks as the exponents grow.
            let Some(e) = self.sample_log(points, &a, budget) else {
                break;
            };
            if best.as_ref().is_none_or(|(b, _)| e < *b) {
                best = Some((e, a.clone()));
            }
        }
        best
    }

    /// The exponents that make the sampling error of `points` smallest, as
    /// far as [`Self::best_shared`] followed by coordinate descent on each
    /// fold's own exponent finds: the error (log₂) and the exponents
    /// (`a[0]` unused), or `None` if no thresholds fit the budget.
    fn best_thresholds(&self, points: &[usize], budget: f64) -> Option<(f64, Vec<u32>)> {
        let (mut err, mut a) = self.best_shared(points, budget)?;
        let top = budget as u32;
        for _ in 0..16 {
            let mut moved = false;
            for j in 1..self.folds {
                let mut keep = a[j];
                for x in 0..=top {
                    a[j] = x;
                    if let Some(e) = self.sample_log(points, &a, budget)
                        && e < err - 1e-12
                    {
                        err = e;
                        keep = x;
                        moved = true;
                    }
                }
                a[j] = keep;
            }
            if !moved {
                break;
            }
        }
        Some((err, a))
    }
}

/// The errors of a BEEP level (see the module documentation): a code of
/// inverse rate `2^log_inv_rate` and dimension `2^log_msg_cols`, `folds`
/// fold rounds, `points[j−1]` DEEP points at fold `j`, `fold_grinding` bits
/// before each fold challenge, `queries` queries, at slack `eta`, over a
/// field of `2^log_q` elements, with every fold round at
/// `2^{−(target − fold_grinding)}`.
///
/// The thresholds are the ones [`SampleModel::best_thresholds`] finds. If
/// none is large enough for that fold error (`t ≥ N + 1` fails), the least
/// thresholds the theorem allows (`t_j = ⌈N⌉ + 1`, `p_j = 1/q`) are used and
/// `fold_bits` is below `target − fold_grinding`.
#[allow(clippy::too_many_arguments)]
pub fn beep_level_bits(
    log_inv_rate: usize,
    log_msg_cols: usize,
    folds: usize,
    eta: f64,
    points: &[usize],
    fold_grinding: usize,
    queries: usize,
    target: usize,
    log_q: f64,
) -> BeepLevelBits {
    level_bits(
        Decoding::johnson(log_inv_rate, log_msg_cols, eta),
        log_msg_cols,
        folds,
        points,
        fold_grinding,
        queries,
        target,
        log_q,
    )
}

fn level_bits(
    bound: Decoding,
    log_msg_cols: usize,
    folds: usize,
    points: &[usize],
    fold_grinding: usize,
    queries: usize,
    target: usize,
    log_q: f64,
) -> BeepLevelBits {
    assert_eq!(points.len(), folds, "one DEEP point count per fold");
    let model = SampleModel::new(bound, log_msg_cols, folds, log_q);
    let Decoding { list, delta_n, .. } = bound;
    let query_bits = query_bits(bound.per_query, queries, log_q);

    let budget = log_q - target as f64 + fold_grinding as f64;
    let best = if budget >= 0.0 && budget.fract() == 0.0 {
        model.best_thresholds(points, budget)
    } else {
        None
    };
    match best {
        Some((log_err, a)) => BeepLevelBits {
            list_size: list,
            delta_n,
            sample_bits: -log_err,
            fold_bits: log_q - budget,
            thresholds: a[1..].to_vec(),
            query_bits,
        },
        None => {
            // The least thresholds: fold round `i` has error `⌈N⌉/q`.
            let tm1 = model.big_n.ceil();
            let mut terms: Vec<f64> = (1..=folds)
                .map(|j| model.fold_term(j, points[j - 1], tm1, 0))
                .collect();
            terms.push(model.binding_term(points[0]));
            BeepLevelBits {
                list_size: list,
                delta_n,
                sample_bits: -log2_sum_exp2(&terms),
                fold_bits: log_q - tm1.log2(),
                thresholds: vec![0; folds.saturating_sub(1)],
                query_bits,
            }
        }
    }
}

/// [`beep_level_bits`] for a level of a security config (its own target);
/// `None` unless it is a BEEP level with a bound and valid DEEP points
/// ([`fold_points`]).
pub fn beep_level_bits_of(level: &LigeritoLevelConfig, log_q: f64) -> Option<BeepLevelBits> {
    let bound = match level.regime {
        SoundnessRegime::Beep => {
            Decoding::johnson(level.log_inv_rate, level.log_msg_cols, level.eta?)
        }
        SoundnessRegime::BeepPrs => Decoding::projected(level.log_inv_rate, level.log_msg_cols)?,
        _ => return None,
    };
    let points = fold_points(&level.deep_points, level.k_recursive, level.ood_samples)?;
    Some(level_bits(
        bound,
        level.log_msg_cols,
        level.k_recursive,
        &points,
        level.fold_grinding_bits,
        level.queries,
        level.target_security_bits,
        log_q,
    ))
}

/// The order of the schedules the solver compares: DEEP values, then the
/// points drawn (the prover evaluates the level's message at all of them).
fn schedule_key(points: &[usize]) -> (usize, usize) {
    (
        level_deep_values(points),
        points.last().copied().unwrap_or(0),
    )
}

/// The DEEP points per fold whose sampling round reaches `target` bits at
/// fold budget `2^budget` with one threshold exponent `a` shared by the
/// folds `j ≥ 2` and the fewest DEEP values ([`level_deep_values`]), then
/// the fewest points drawn; `None` if no schedule of at most
/// [`BEEP_MAX_POINTS`] points per fold reaches it.
///
/// For each `a`, let `lo_j` be the least points whose fold-`j` term alone
/// is `log₂(k+1)` bits below the target, so that the schedule `lo` (made
/// non-decreasing) passes. A point changes a term by `log₂(q/(k−j+d))`
/// bits, far more than `log₂(k+1)`, so a schedule that passes has
/// `m_j ≥ lo_j − 1`, and `lo_j + 1` points make the term negligible: the
/// search tries `m_j ∈ {lo_j − 1, lo_j, lo_j + 1}` for every fold, made
/// non-decreasing (`{lo_j − 1, lo_j}` above [`SCHEDULE_FULL_SEARCH_FOLDS`]
/// folds). [`refine_fold_points`] then gives each fold its own exponent.
fn shared_fold_points(model: &SampleModel, target: usize, budget: f64) -> Option<Vec<usize>> {
    if budget < 0.0 || budget.fract() != 0.0 {
        return None;
    }
    let k = model.folds;
    let goal = -(target as f64) - 1e-9;
    let share = ((k + 1) as f64).log2();
    let choices: usize = if k <= SCHEDULE_FULL_SEARCH_FOLDS {
        3
    } else {
        2
    };
    let key = schedule_key;
    let mut best: Option<((usize, usize), Vec<usize>)> = None;
    let mut points = vec![0usize; k];
    let mut a = vec![0u32; k];
    for shared in 0..=(budget as u32) {
        a[1..].fill(shared);
        if model.t_minus_1(1, &a, budget) < model.big_n {
            break;
        }
        let lo: Option<Vec<usize>> = (1..=k)
            .map(|j| {
                let tm1 = model.t_minus_1(j, &a, budget);
                (1..=BEEP_MAX_POINTS)
                    .find(|&m| model.fold_term(j, m, tm1, a[j - 1]) <= goal - share)
            })
            .collect();
        let Some(lo) = lo else { continue };
        for code in 0..choices.pow(k as u32) {
            let mut c = code;
            let mut run = 1usize;
            for (slot, &l) in points.iter_mut().zip(&lo) {
                let m = (l + c % choices)
                    .saturating_sub(1)
                    .clamp(1, BEEP_MAX_POINTS);
                c /= choices;
                run = run.max(m);
                *slot = run;
            }
            let candidate = key(&points);
            if best.as_ref().is_some_and(|(b, _)| candidate >= *b) {
                continue;
            }
            if model
                .sample_log(&points, &a, budget)
                .is_some_and(|e| e <= goal)
            {
                best = Some((candidate, points.clone()));
            }
        }
    }
    best.map(|(_, points)| points)
}

/// `shared` ([`shared_fold_points`]) with one point fewer at some of its
/// folds, when each fold's own threshold exponent
/// ([`SampleModel::best_thresholds`]) lets it pass with fewer DEEP values
/// (then fewer points drawn). An exponent moves a term by far less than a
/// point, so one point fewer per fold is as far as it goes; the search
/// tries every set of folds (at most two of them above
/// [`SCHEDULE_FULL_SEARCH_FOLDS`] folds).
fn refine_fold_points(
    model: &SampleModel,
    target: usize,
    budget: f64,
    shared: &[usize],
) -> Vec<usize> {
    let k = model.folds;
    let goal = -(target as f64) - 1e-9;
    let full = k <= SCHEDULE_FULL_SEARCH_FOLDS;
    let mut best_key = schedule_key(shared);
    let mut result = shared.to_vec();
    let mut points = vec![0usize; k];
    let masks: Vec<u64> = if full {
        (1u64..1u64 << k).collect()
    } else {
        let mut masks: Vec<u64> = (0..k.min(64)).map(|i| 1u64 << i).collect();
        for i in 0..k.min(64) {
            for j in i + 1..k.min(64) {
                masks.push((1u64 << i) | (1u64 << j));
            }
        }
        masks
    };
    for mask in masks {
        let mut run = 1usize;
        for (j, slot) in points.iter_mut().enumerate() {
            let m = shared[j].saturating_sub(((mask >> j) & 1) as usize).max(1);
            run = run.max(m);
            *slot = run;
        }
        let candidate = schedule_key(&points);
        if candidate >= best_key {
            continue;
        }
        if model
            .best_thresholds(&points, budget)
            .is_some_and(|(e, _)| e <= goal)
        {
            best_key = candidate;
            result.clone_from(&points);
        }
    }
    result
}

/// One solved BEEP level.
#[derive(Clone, Debug)]
struct SolvedLevel {
    eta: Option<f64>,
    points: Vec<usize>,
    fold_grinding: usize,
    queries: usize,
    bits: BeepLevelBits,
    bytes: f64,
}

/// The cheapest BEEP level of a shape: for each slack of [`BEEP_ETAS`] the
/// least query count, then for each fold grinding from the least feasible
/// one up to [`BEEP_EXTRA_FOLD_GRINDING`] more the DEEP points per fold with
/// the fewest DEEP values ([`shared_fold_points`], then
/// [`refine_fold_points`]); the estimated proof bytes decide, then less
/// grinding, then the larger slack. The refinement saves at most one point
/// per fold, so it only runs where that could change the choice.
fn solve_beep_level(
    projected: bool,
    log_inv_rate: usize,
    log_msg_cols: usize,
    folds: usize,
    target: usize,
    query_grinding: usize,
    log_q: f64,
) -> Result<SolvedLevel, String> {
    let bounds = if projected {
        vec![
            Decoding::projected(log_inv_rate, log_msg_cols)
                .ok_or("PRS requires at least 32 columns and at most 2^30 positions")?,
        ]
    } else {
        BEEP_ETAS
            .iter()
            .map(|&eta| Decoding::johnson(log_inv_rate, log_msg_cols, eta))
            .collect()
    };
    let positions = 1usize << (log_msg_cols + log_inv_rate);
    // Echoed DEEP values and fold nonces (proof struct and transcript),
    // opened rows, and a multi-proof of about log₂(n/Q) hashes per query.
    let bytes = |points: &[usize], queries: usize, fold_grinding: usize| {
        let path = ((positions as f64).log2() - (queries as f64).log2()).max(0.0);
        let nonces = if fold_grinding > 0 { folds } else { 0 };
        32.0 * level_deep_values(points) as f64
            + 16.0 * nonces as f64
            + queries as f64 * (16.0 * (1u64 << folds) as f64 + 32.0 * path)
    };
    // (bound, queries, fold grinding, budget, shared points), in order.
    let mut shared = Vec::new();
    for bound in bounds {
        if bound.delta_n <= 0.0 {
            continue;
        }
        let per_q = bound.per_query;
        let need = target.saturating_sub(query_grinding) as f64;
        // The least query count whose round ([`query_round_bits`]) reaches
        // `need` bits: the batching term moves it by at most one query.
        let mut queries = ((need / per_q) - 1e-9).ceil().max(1.0) as usize;
        while queries <= positions && query_bits(per_q, queries, log_q) + 1e-9 < need {
            queries += 1;
        }
        if queries > positions {
            continue;
        }
        let model = SampleModel::new(bound, log_msg_cols, folds, log_q);
        // Least fold grinding with a feasible threshold.
        let least = ((model.big_n.log2() - (log_q - target as f64))
            .ceil()
            .max(0.0)) as usize;
        for fold_grinding in least..=least + BEEP_EXTRA_FOLD_GRINDING {
            if fold_grinding > 32 {
                break;
            }
            let budget = log_q - target as f64 + fold_grinding as f64;
            if let Some(points) = shared_fold_points(&model, target, budget) {
                shared.push((bound, queries, fold_grinding, budget, points));
            }
        }
    }
    let floor = shared
        .iter()
        .map(|(_, queries, fold_grinding, _, points)| bytes(points, *queries, *fold_grinding))
        .fold(f64::INFINITY, f64::min);
    let mut best: Option<SolvedLevel> = None;
    for (bound, queries, fold_grinding, budget, points) in shared {
        // The refinement saves at most one point per fold.
        let saving = 32.0 * (folds + 1) as f64;
        let points = if bytes(&points, queries, fold_grinding) - saving <= floor {
            let model = SampleModel::new(bound, log_msg_cols, folds, log_q);
            refine_fold_points(&model, target, budget, &points)
        } else {
            points
        };
        if best.as_ref().is_some_and(|b| {
            (bytes(&points, queries, fold_grinding), fold_grinding) >= (b.bytes, b.fold_grinding)
        }) {
            continue;
        }
        let bits = level_bits(
            bound,
            log_msg_cols,
            folds,
            &points,
            fold_grinding,
            queries,
            target,
            log_q,
        );
        if bits.fold_bits + fold_grinding as f64 + 1e-9 < target as f64
            || bits.sample_bits < target as f64 + 1e-9
        {
            continue;
        }
        let candidate = SolvedLevel {
            eta: bound.eta,
            bytes: bytes(&points, queries, fold_grinding),
            points,
            fold_grinding,
            queries,
            bits,
        };
        best = Some(candidate);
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
    ladder(
        m,
        r0,
        k0,
        k_rec,
        final_log,
        target,
        query_grinding,
        hash,
        false,
    )
}

/// BEEP v2 with a width-eight PRS code at every commitment. Leave five
/// variables in the clear so even the last parent has dimension >= 32.
pub fn beep_prs_ladder(
    m: usize,
    r0: usize,
    k0: usize,
    target: usize,
    query_grinding: usize,
    hash: &str,
) -> Result<LigeritoSecurityConfig, String> {
    if !(20..=35).contains(&m) || !(1..=10).contains(&r0) || k0 >= m - 7 - 5 {
        return Err("unsupported BEEP-PRS ladder geometry".into());
    }
    ladder(m, r0, k0, 3, 5, target, query_grinding, hash, true)
}

fn ladder(
    m: usize,
    r0: usize,
    k0: usize,
    k_rec: usize,
    final_log: usize,
    target: usize,
    query_grinding: usize,
    hash: &str,
    projected: bool,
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
        let kr = k_rec.min(if projected { n_run - final_log } else { n_run });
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
            projected,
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
            regime: if projected {
                SoundnessRegime::BeepPrs
            } else {
                SoundnessRegime::Beep
            },
            eta: s.eta,
            proximity_loss: None,
            queries: s.queries,
            grinding_bits: query_grinding,
            fold_grinding_bits: s.fold_grinding,
            ood_samples: *s.points.last().expect("a level folds"),
            deep_points: s.points,
            target_security_bits: target,
            // Rounded as the crate's other solvers round them: the
            // diagnostics are part of the config that callers hash into
            // their transcripts, and the last bits of a sum of logarithms
            // are not the same on every platform. Validation recomputes
            // the bits and checks those against the target.
            expected_eps_pg_bits: round1(s.bits.fold_bits),
            expected_eps_query_bits: round1(s.bits.query_bits),
            expected_eps_ood_bits: Some(round1(s.bits.sample_bits)),
        });
    }
    let cfg = LigeritoSecurityConfig {
        m,
        log_n,
        initial_k: k0,
        target_security_bits: target,
        analysis_version: if projected {
            PRS_ANALYSIS
        } else {
            BEEP_ANALYSIS
        }
        .into(),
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
        .is_some_and(|level| level.regime.is_beep())
}

/// The DEEP points of each fold of each level, from a config's
/// `ood_samples`, `deep_points` and fold counts; `None` unless every level
/// has a valid schedule ([`fold_points`]).
fn config_fold_points(
    ood_samples: &[usize],
    deep_points: &[Vec<usize>],
    initial_k: usize,
    recursive_ks: &[usize],
) -> Option<Vec<Vec<usize>>> {
    if !deep_points.is_empty() && deep_points.len() != ood_samples.len() {
        return None;
    }
    (0..ood_samples.len())
        .map(|level| {
            let folds = level_folds(initial_k, recursive_ks, level)?;
            let schedule = deep_points.get(level).map_or(&[][..], Vec::as_slice);
            fold_points(schedule, folds, ood_samples[level])
        })
        .collect()
}

/// The DEEP points of each fold of each level of a BEEP verifier config, or
/// `None` if they are not valid schedules (see [`fold_points`]).
pub fn verifier_fold_points(config: &VerifierConfig) -> Option<Vec<Vec<usize>>> {
    let points = config_fold_points(
        &config.ood_samples,
        &config.deep_points,
        config.initial_k,
        &config.recursive_ks,
    )?;
    (points.len() == config.recursive_steps + 1).then_some(points)
}

/// [`verifier_fold_points`] for a prover config.
pub fn prover_fold_points(config: &ProverConfig) -> Option<Vec<Vec<usize>>> {
    let points = config_fold_points(
        &config.ood_samples,
        &config.deep_points,
        config.initial_k,
        &config.recursive_ks,
    )?;
    (points.len() == config.recursive_steps + 1).then_some(points)
}

/// The number of DEEP values a proof under `config` carries. With `early`
/// (level 0's samples made ahead of the opening, [`EarlyClaim`]) the
/// answers of level 0 are the caller's and not among them.
pub fn deep_value_count(config: &VerifierConfig, early: bool) -> Option<usize> {
    let schedules = verifier_fold_points(config)?;
    let total = schedules.iter().try_fold(0usize, |total, points| {
        total.checked_add(level_deep_values(points))
    })?;
    if early {
        total.checked_sub(*schedules.first()?.first()?)
    } else {
        Some(total)
    }
}

/// The DEEP points level 0 draws and the ones it answers before its folds
/// (`m_k` and `m_1` of its schedule): the shape of an [`EarlyClaim`].
pub fn level0_points(config: &VerifierConfig) -> Option<(usize, usize)> {
    let schedules = verifier_fold_points(config)?;
    let level0 = schedules.first()?;
    Some((*level0.last()?, *level0.first()?))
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

/// What the two kernels below ([`deep_partial_evals`], [`add_eq_claims`])
/// are made of: sums `Σ a·b` over GF(2^128), reduced once, in which one
/// factor of each product is read from a table prepared once ([`Factor`])
/// and the other stays in registers for several products ([`Loaded`]).
///
/// On aarch64 with PMULL a product is Karatsuba's three carryless
/// multiplications (`lo·lo`, `hi·hi`, `(lo ^ hi)·(lo ^ hi)`): the table
/// stores its factor's `lo ^ hi`, and the other factor's is computed once
/// for all its products. The three partial sums are recombined and reduced
/// once per sum, so each result is the field element that reduced products
/// give. The field crate's `Gf128PreparedAcc` takes four multiplications
/// per product, and these kernels run at the rate of the multiplier (a
/// P-core of an Apple M5 Pro: 0.35 ns per product here against 0.46,
/// `bench_lane_kernels`).
#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
mod sums {
    use super::Gf128;
    use ::field::gf128::neon::{pmull_hi, pmull_lo, reduce_256};
    use core::arch::aarch64::{
        uint64x2_t, vdupq_n_u64, veorq_u64, vextq_u64, vgetq_lane_u64, vld1q_u64, vmull_p64,
        vreinterpretq_u64_p128, vst1q_u64,
    };

    /// A table entry: an element and its `lo ^ hi` (24 bytes).
    #[derive(Clone, Copy)]
    #[repr(C)]
    pub(super) struct Factor {
        words: [u64; 2],
        cross: u64,
    }

    impl Factor {
        #[inline(always)]
        pub(super) fn new(value: Gf128) -> Self {
            Self {
                words: [value.lo, value.hi],
                cross: value.lo ^ value.hi,
            }
        }
    }

    /// An element in registers, with its `lo ^ hi` (in the low lane).
    #[derive(Clone, Copy)]
    pub(super) struct Loaded {
        value: uint64x2_t,
        cross: uint64x2_t,
    }

    impl Loaded {
        #[inline(always)]
        pub(super) fn new(value: &Gf128) -> Self {
            // SAFETY: NEON is enabled under this module's `cfg`; the two
            // words are read from an array of two `u64`s.
            unsafe {
                let value = vld1q_u64([value.lo, value.hi].as_ptr());
                Self {
                    value,
                    cross: veorq_u64(value, vextq_u64::<1>(value, value)),
                }
            }
        }
    }

    /// An unreduced sum of products: Karatsuba's three partial sums.
    #[derive(Clone, Copy)]
    pub(super) struct Sum {
        low: uint64x2_t,
        high: uint64x2_t,
        cross: uint64x2_t,
    }

    impl Sum {
        #[inline(always)]
        pub(super) fn zero() -> Self {
            // SAFETY: NEON is enabled under this module's `cfg`.
            let zero = unsafe { vdupq_n_u64(0) };
            Self {
                low: zero,
                high: zero,
                cross: zero,
            }
        }

        /// `self += a·b`.
        #[inline(always)]
        pub(super) fn add(&mut self, a: &Loaded, b: &Factor) {
            // SAFETY: NEON and PMULL are enabled under this module's `cfg`;
            // the load reads the two `u64`s of `b.words`.
            unsafe {
                let words = vld1q_u64(b.words.as_ptr());
                self.low = veorq_u64(self.low, pmull_lo(a.value, words));
                self.high = veorq_u64(self.high, pmull_hi(a.value, words));
                self.cross = veorq_u64(
                    self.cross,
                    vreinterpretq_u64_p128(vmull_p64(vgetq_lane_u64::<0>(a.cross), b.cross)),
                );
            }
        }

        /// The sum as a field element: with `mid = cross ^ low ^ high`, the
        /// 256-bit product `low ^ mid·X^64 ^ high·X^128`, reduced.
        #[inline(always)]
        pub(super) fn reduce(self) -> Gf128 {
            // SAFETY: NEON and PMULL are enabled under this module's `cfg`;
            // the store writes the two `u64`s of `out`.
            unsafe {
                let zero = vdupq_n_u64(0);
                let mid = veorq_u64(self.cross, veorq_u64(self.low, self.high));
                let low = veorq_u64(self.low, vextq_u64::<1>(zero, mid));
                let high = veorq_u64(self.high, vextq_u64::<1>(mid, zero));
                let mut out = [0u64; 2];
                vst1q_u64(out.as_mut_ptr(), reduce_256(low, high));
                Gf128::new(out[0], out[1])
            }
        }
    }
}

/// [`sums`] without PMULL: the field crate's prepared multiplier and its
/// accumulator.
#[cfg(not(all(target_arch = "aarch64", target_feature = "aes")))]
mod sums {
    use super::{Gf128, Gf128PreparedAcc, PreparedGf128Mul};

    #[derive(Clone, Copy)]
    pub(super) struct Factor(PreparedGf128Mul);

    impl Factor {
        #[inline(always)]
        pub(super) fn new(value: Gf128) -> Self {
            Self(PreparedGf128Mul::new(value))
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct Loaded(Gf128);

    impl Loaded {
        #[inline(always)]
        pub(super) fn new(value: &Gf128) -> Self {
            Self(*value)
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct Sum(Gf128PreparedAcc);

    impl Sum {
        #[inline(always)]
        pub(super) fn zero() -> Self {
            Self(Gf128PreparedAcc::zero())
        }

        #[inline(always)]
        pub(super) fn add(&mut self, a: &Loaded, b: &Factor) {
            self.0.add_mul(&a.0, &b.0);
        }

        #[inline(always)]
        pub(super) fn reduce(self) -> Gf128 {
            self.0.reduce()
        }
    }
}

use sums::{Factor, Loaded, Sum};

/// Variables of the inner block of [`deep_partial_evals`]: its `eq` table
/// is split there. A block (`2^8` columns times the lanes, 64 KiB at 16
/// lanes) and the block's factors (37 KiB at six points) stay in the L1 of
/// a P-core of an Apple M5 Pro; measured there on all cores
/// (`bench_deep_kernels`), `2^8` columns are 5 to 10 % faster than `2^7` and
/// as fast as `2^9` from `2^19` elements on.
const DEEP_LO_VARS: usize = 8;

/// Below this many elements the kernels below stay on one thread.
const DEEP_PAR_MIN: usize = 1 << 14;

/// Points whose sums [`deep_partial_evals`] keeps in registers at once
/// (three NEON registers each).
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
/// `[c][j]` of the `G` points (`stride` apart per column), from the first
/// of the `G` points on: when that is not a column's first point, the last
/// column's chunk is short, and still holds the `G` weights. One read of
/// each element serves the `G` points, whose accumulators stay in registers.
#[inline(always)]
fn lane_sums<const G: usize>(
    rows: &[Gf128],
    lanes: usize,
    lane: usize,
    weights: &[Factor],
    stride: usize,
) -> [Gf128; G] {
    let mut acc = [Sum::zero(); G];
    debug_assert_eq!(weights.chunks(stride).len(), rows.len() / lanes);
    for (row, w) in rows.chunks_exact(lanes).zip(weights.chunks(stride)) {
        let x = Loaded::new(&row[lane]);
        for (a, p) in acc.iter_mut().zip(&w[..G]) {
            a.add(&x, p);
        }
    }
    acc.map(Sum::reduce)
}

/// For every point `i`, the lane vector
/// `W_i[lane] = Σ_c eq(tail_i, c) · f[c·2^k + lane]`: the multilinear
/// extension of each of `f`'s `2^k` lanes (the low `k` index bits) at the
/// point's column coordinates `tail_i` (its last `log₂|f| − k`).
///
/// One pass over `f`, `m` products per element. The `eq` tables are split
/// after [`DEEP_LO_VARS`] variables: the low factors are prepared once
/// ([`Factor`], reused by every block), each block of `2^7`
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
        prepared.extend(eq_lo.iter().map(|eq| Factor::new(eq[c])));
    }
    let eq_hi: Vec<Vec<Gf128>> = tails.iter().map(|t| build_eq_table(&t[d_lo..])).collect();
    let block = lanes << d_lo;
    let width = m * lanes;
    // Adds block `h`'s contribution to `outer` (`[i][lane]`, unreduced).
    // The points in groups of at most `DEEP_GROUP`, of sizes as equal as
    // can be (nine points are five and four, not eight and one: a group
    // costs a read of the block, and one point alone has the cost of its
    // products not shared).
    let groups = m.div_ceil(DEEP_GROUP);
    let body = |h: usize, outer: &mut [Gf128Product]| {
        let rows = &f[h * block..(h + 1) * block];
        let mut g0 = 0;
        for group in 0..groups {
            let g = m / groups + usize::from(group < m % groups);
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

/// Variables of the inner block of [`add_eq_claims`]: its low factors (74
/// KiB at six points) stay in a P-core's L1. Measured with
/// `bench_deep_kernels`: the fastest split up to `2^19` elements, where a
/// level's basis is, and within 5 % of the best above.
const ADD_LO_VARS: usize = 9;

/// `basis[x] += Σ_i γ_i · eq(point_i, x)`, in one pass: the `eq` tables are
/// split after [`ADD_LO_VARS`] variables, the low tables prepared once
/// ([`Factor`]) and each block's `m` coefficients `γ_i·eq_hi_i(h)` loaded
/// once and applied to them (`m` products per element, one reduction).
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
    // Low factors, `[c][i]`: one element's `m` factors adjacent.
    let mut eq_lo_t = vec![Factor::new(Gf128::ZERO); m << lo];
    for (i, p) in points.iter().enumerate() {
        for (c, v) in build_eq_table(&p[..lo]).into_iter().enumerate() {
            eq_lo_t[c * m + i] = Factor::new(v);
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
        let coeffs: Vec<Loaded> = eq_hi.iter().map(|e| Loaded::new(&e[h])).collect();
        for (slot, w) in chunk.iter_mut().zip(eq_lo_t.chunks_exact(m)) {
            let mut acc = Sum::zero();
            for (c, e) in coeffs.iter().zip(w) {
                acc.add(c, e);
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

/// Level 0's DEEP samples when they are made ahead of the opening: the
/// level's `m_k` points (each of the message's `log₂|f|` coordinates) and
/// the answers `MLE(f)(z_i)` to the first `m_1` of them
/// ([`level0_points`]).
///
/// [`recursive_prover_with_basis_beep`] otherwise draws the points itself,
/// right after the target and the root. A caller that opens a commitment
/// against a claim made after it (a polynomial commitment inside a larger
/// protocol) can draw them right after the commitment instead, before
/// anything else depends on the committed message, and give them back here.
/// The answers then pin the message among those whose codewords are close
/// to the committed word, with the binding term `L²((k+d)/q)^{m_1}/2` of
/// `t:beep_codeswitch` that [`beep_level_bits`] counts at level 0, so the
/// commitment needs no other out-of-domain sample; and the folds are sound
/// as before, because the events that the sampling error bounds depend on
/// the committed word, on the points and on the fold challenges, not on the
/// claim that is opened (the events `D_{j,i}` in the paper's proof of
/// `t:beep_soundness` take a maximum over the linear constraints and the
/// prover's replies).
///
/// The caller draws the points with its own verifier, sends the answers
/// ([`early_samples`]) before any later challenge, and binds both in the
/// transcript of the opening before its first challenge.
#[derive(Clone, Copy, Debug)]
pub struct EarlyClaim<'a> {
    pub points: &'a [Vec<Gf128>],
    pub answers: &'a [Gf128],
}

/// The prover's side of an [`EarlyClaim`]: the claim and the lane vectors
/// of its points ([`early_samples`]).
#[derive(Clone, Copy, Debug)]
pub struct EarlySamples<'a> {
    pub claim: EarlyClaim<'a>,
    pub lanes: &'a [Vec<Gf128>],
}

/// The prover's work for an [`EarlyClaim`], one pass over `message` (level
/// 0's, of `2^folds` lanes): the lane vectors of all the `points`, and the
/// answers `MLE(message)(z_i)` to the first `answered` of them.
pub fn early_samples(
    message: &[Gf128],
    folds: usize,
    points: &[Vec<Gf128>],
    answered: usize,
) -> (Vec<Vec<Gf128>>, Vec<Gf128>) {
    assert!(answered <= points.len(), "more answers than points");
    let vars = message.len().trailing_zeros() as usize;
    assert!(
        points.iter().all(|p| p.len() == vars) && folds <= vars,
        "DEEP point arity"
    );
    let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[folds..]).collect();
    let lanes = deep_partial_evals(message, folds, &tails);
    let answers = lanes[..answered]
        .iter()
        .zip(points)
        .map(|(w, p)| mle_at(w, &p[..folds]))
        .collect();
    (lanes, answers)
}

/// One level's DEEP claims, prover side: the level's points, their lane
/// vectors ([`deep_partial_evals`], all made in the level's one pass over
/// its message) folded along, and the claims of the points in the chain.
struct DeepProver {
    points: Vec<Vec<Gf128>>,
    /// The points each fold uses, `m_1 ≤ … ≤ m_k = points.len()`.
    schedule: Vec<usize>,
    values: Vec<Gf128>,
    lanes: Vec<Vec<Gf128>>,
    folds: usize,
    round: usize,
}

/// A fold round's DEEP message, prover side.
struct DeepRound {
    /// `p_i(0)` of the points that enter the chain at this round.
    entering: Vec<Gf128>,
    /// The slopes of all the points the round uses.
    slopes: Vec<Gf128>,
}

impl DeepProver {
    /// Draw the level's `m_k` points over `f`'s variables, evaluate the
    /// lanes of `f` at all of them in one pass, and send `MLE(f)(z_i)` for
    /// the first `m_1`. The points that enter later ride in the same pass:
    /// it is bound by reading `f`, so an extra point costs far less there
    /// than a pass of its own over a folded message.
    fn sample<Ch: Challenger>(
        challenger: &mut Ch,
        f: &[Gf128],
        folds: usize,
        schedule: &[usize],
        out: &mut Vec<Gf128>,
    ) -> Self {
        let vars = f.len().trailing_zeros() as usize;
        let drawn = *schedule.last().expect("a BEEP level folds");
        let points: Vec<Vec<Gf128>> = (0..drawn)
            .map(|_| challenger.sample_f128_vec(vars))
            .collect();
        let tails: Vec<&[Gf128]> = points.iter().map(|p| &p[folds..]).collect();
        let lanes = deep_partial_evals(f, folds, &tails);
        let values: Vec<Gf128> = lanes[..schedule[0]]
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
            schedule: schedule.to_vec(),
            values,
            lanes,
            folds,
            round: 0,
        }
    }

    /// Level 0's samples as the caller made them ([`EarlySamples`], for a
    /// message of `vars` variables): nothing is drawn and nothing is sent.
    fn given(early: EarlySamples<'_>, vars: usize, folds: usize, schedule: &[usize]) -> Self {
        let EarlySamples { claim, lanes } = early;
        let drawn = *schedule.last().expect("a BEEP level folds");
        assert_eq!(claim.points.len(), drawn, "early DEEP points");
        assert_eq!(claim.answers.len(), schedule[0], "early DEEP answers");
        assert!(
            claim.points.iter().all(|p| p.len() == vars),
            "early DEEP point arity"
        );
        assert!(
            lanes.len() == drawn && lanes.iter().all(|w| w.len() == 1usize << folds),
            "early DEEP lane vectors"
        );
        debug_assert!(
            claim
                .answers
                .iter()
                .zip(lanes)
                .zip(claim.points)
                .all(|((&v, w), p)| mle_at(w, &p[..folds]) == v)
        );
        Self {
            points: claim.points.to_vec(),
            schedule: schedule.to_vec(),
            values: claim.answers.to_vec(),
            lanes: lanes.to_vec(),
            folds,
            round: 0,
        }
    }

    /// Send this round's DEEP message: the slope `p_i(1) − p_i(0)` of every
    /// point in the chain, and `p_i(0)` then the slope of every point that
    /// enters it.
    fn send<Ch: Challenger>(&self, challenger: &mut Ch, out: &mut Vec<Gf128>) -> DeepRound {
        let j = self.round;
        debug_assert!(j < self.folds);
        let before = self.values.len();
        let now = self.schedule[j];
        let mut entering = Vec::with_capacity(now - before);
        let mut slopes = Vec::with_capacity(now);
        for (i, (w, p)) in self.lanes[..now].iter().zip(&self.points).enumerate() {
            let rest = &p[j + 1..self.folds];
            if i >= before {
                let even: Vec<Gf128> = w.iter().step_by(2).copied().collect();
                let p0 = mle_at(&even, rest);
                challenger.observe_f128(p0);
                out.push(p0);
                entering.push(p0);
            }
            let diff: Vec<Gf128> = w.as_chunks::<2>().0.iter().map(|c| c[0] + c[1]).collect();
            let s = mle_at(&diff, rest);
            challenger.observe_f128(s);
            out.push(s);
            slopes.push(s);
        }
        DeepRound { entering, slopes }
    }

    /// Fold the claims, and the lane vectors of all the points, at the
    /// round's challenge.
    fn fold(&mut self, round: &DeepRound, r: Gf128) {
        let j = self.round;
        let before = self.values.len();
        for (i, &s) in round.slopes.iter().enumerate() {
            if i < before {
                self.values[i] += s * (r + self.points[i][j]);
            } else {
                self.values.push(round.entering[i - before] + s * r);
            }
        }
        for w in &mut self.lanes {
            *w = partial_eval_lsb(w, &[r]);
        }
        debug_assert!(
            self.values
                .iter()
                .zip(&self.lanes)
                .zip(&self.points)
                .all(|((&v, w), p)| mle_at(w, &p[j + 1..self.folds]) == v)
        );
        self.round += 1;
    }

    /// The claims on the folded message: `(tail_i, b_i)` for all the points.
    fn into_claims(self) -> DeepClaims {
        debug_assert_eq!(self.round, self.folds);
        debug_assert_eq!(self.values.len(), self.points.len());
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
/// `ood_samples[ℓ]` is the number of DEEP points level `ℓ` draws,
/// `deep_points[ℓ]` the points each of its folds uses, and
/// `fold_grinding_bits[ℓ]` the bits ground before every fold challenge of
/// level `ℓ`). `first_msg`, when given, is the first sumcheck message,
/// computed by the caller while building `b`. `early`, when given, is level
/// 0's DEEP samples as the caller made them ahead of the opening
/// ([`EarlySamples`]): level 0 then draws no points here and the proof's
/// DEEP values start at its first fold.
#[allow(clippy::too_many_arguments)]
pub fn recursive_prover_with_basis_beep<'a, Ch: Challenger>(
    config: &ProverConfig,
    packed_witness: impl Into<Cow<'a, [Gf128]>>,
    b_initial: Vec<Gf128>,
    target: Gf128,
    l0_codeword: &[Gf128],
    l0_tree: &[Hash],
    first_msg: Option<SumcheckMessage>,
    early: Option<EarlySamples<'_>>,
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
    let schedules =
        prover_fold_points(config).expect("a BEEP config with valid DEEP points per fold");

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
    if config.projected_rs {
        challenger.observe_label(prs::DOMAIN);
    }
    challenger.observe_bytes(&initial_root);

    let mut deep_values: Vec<Gf128> = Vec::new();
    let mut fold_grinding_nonces: Vec<u64> = Vec::new();

    // Level 0: the DEEP samples, before any fold challenge (the caller's,
    // when it made them ahead of the opening).
    let mut deep = match early {
        Some(early) => DeepProver::given(early, log_n, initial_k, &schedules[0]),
        None => DeepProver::sample(
            challenger,
            &packed_witness,
            initial_k,
            &schedules[0],
            &mut deep_values,
        ),
    };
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
        let deep_round = deep.send(challenger, &mut deep_values);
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
        deep.fold(&deep_round, ri);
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
        let wtns = if config.projected_rs {
            let mat = prs::encode(sc_prover.f(), log_msg_cols, log_inv_rate);
            commit_rows(
                mat,
                1 << (log_msg_cols + log_inv_rate),
                1 << k_level,
                config.merkle_hash,
            )
        } else {
            let ntt = AdditiveNttF128::standard(log_msg_cols + log_inv_rate);
            ligero_commit(
                sc_prover.f(),
                log_msg_cols,
                k_level,
                log_inv_rate,
                &ntt,
                config.merkle_hash,
            )
        };
        let root = wtns.root();
        challenger.observe_bytes(&root);
        recursive_roots.push(root);
        lap(P_COMMIT, &mut tm);

        // Its DEEP samples (the code switch's first round).
        let mut deep = DeepProver::sample(
            challenger,
            sc_prover.f(),
            k_level,
            &schedules[level],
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
        let rate = config.log_inv_rates[level - 1];
        let (mut basis, mut enforced) = if config.projected_rs {
            (
                prs::basis(n_level, rate, &queries, &alpha),
                induce_sumcheck_enforced_sum(&opened_rows, &level_rs, &queries, &alpha),
            )
        } else {
            induce_sumcheck_poly_auto(
                n_level,
                rate,
                &eval_sk_at_vks(n_level),
                &opened_rows,
                &level_rs,
                &queries,
                &alpha,
            )
        };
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
            let deep_round = deep.send(challenger, &mut deep_values);
            let bits = fold_bits(level);
            if bits > 0 {
                fold_grinding_nonces.push(challenger.grind_pow(bits));
            }
            let ri = challenger.sample_f128();
            let msg = sc_prover.fold(ri);
            challenger.observe_f128(msg.u_0);
            challenger.observe_f128(msg.u_2);
            deep.fold(&deep_round, ri);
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
    /// The proof carries no DEEP values: they are read from the
    /// challenger's stream of prover messages.
    deep_from_stream: bool,
}

impl Cursor<'_> {
    /// The next DEEP value, absorbed: the proof's, or the next field
    /// element of the challenger's stream ([`Challenger::receive_f128`];
    /// `None` when it has none left, or no stream).
    fn deep_value<Ch: Challenger>(&mut self, challenger: &mut Ch) -> Option<Gf128> {
        if self.deep_from_stream {
            return challenger.receive_f128();
        }
        let v = *self.proof.ood_values.get(self.deep)?;
        self.deep += 1;
        challenger.observe_f128(v);
        Some(v)
    }

    fn message<Ch: Challenger>(&mut self, challenger: &mut Ch) -> SumcheckMessage {
        let msg = self.proof.sumcheck_transcript[self.tx];
        self.tx += 1;
        challenger.observe_f128(msg.u_0);
        challenger.observe_f128(msg.u_2);
        msg
    }
}

/// A level's DEEP samples, verifier side: all the level's points, then the
/// answers for the first `schedule[0]`.
fn verify_samples<Ch: Challenger>(
    challenger: &mut Ch,
    cursor: &mut Cursor<'_>,
    vars: usize,
    folds: usize,
    schedule: &[usize],
) -> Option<DeepClaims> {
    let drawn = *schedule.last()?;
    let mut points = Vec::with_capacity(drawn);
    for _ in 0..drawn {
        points.push(challenger.try_sample_f128_vec(vars)?);
    }
    let values = (0..schedule[0])
        .map(|_| cursor.deep_value(challenger))
        .collect::<Option<_>>()?;
    Some(DeepClaims {
        points,
        values,
        folds,
    })
}

/// A level's fold rounds, verifier side: the slopes of the points in the
/// chain and the `(p_i(0), slope)` of the points that enter it, the proof
/// of work, the challenge, the next sumcheck message; the claims follow the
/// challenge. Returns the level's challenges.
#[allow(clippy::too_many_arguments)]
fn verify_folds<Ch: Challenger>(
    challenger: &mut Ch,
    cursor: &mut Cursor<'_>,
    bits: u32,
    claims: &mut DeepClaims,
    schedule: &[usize],
    t_r: &mut Gf128,
    running_quad: &mut RoundQuad,
    ris: &mut Vec<Gf128>,
) -> Option<Vec<Gf128>> {
    let mut level_rs = Vec::with_capacity(claims.folds);
    for (j, &now) in schedule.iter().enumerate().take(claims.folds) {
        let before = claims.values.len();
        let slopes: Vec<Gf128> = (0..before)
            .map(|_| cursor.deep_value(challenger))
            .collect::<Option<_>>()?;
        let entering: Vec<(Gf128, Gf128)> = (before..now)
            .map(|_| {
                Some((
                    cursor.deep_value(challenger)?,
                    cursor.deep_value(challenger)?,
                ))
            })
            .collect::<Option<_>>()?;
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
        claims
            .values
            .extend(entering.iter().map(|&(p0, s)| p0 + s * ri));
        ris.push(ri);
        level_rs.push(ri);
    }
    Some(level_rs)
}

/// Verifier of [`recursive_prover_with_basis_beep`]. `eval_b_residual` is
/// called once, as in [`super::recursive_verifier_with_basis_succinct`]:
/// with all fold challenges and `yr_log_n`, it returns `b` at the residual
/// for every `yr` position. `early` is level 0's DEEP samples when the
/// caller made them ahead of the opening ([`EarlyClaim`]), which its
/// transcript binds.
#[allow(clippy::too_many_arguments)]
pub fn recursive_verifier_with_basis_succinct_beep<Ch, F>(
    config: &VerifierConfig,
    proof: &LigeritoProof,
    log_n: usize,
    target: Gf128,
    expected_initial_root: &Hash,
    early: Option<EarlyClaim<'_>>,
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
        early,
        eval_b_residual,
        challenger,
    )
    .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
fn verify_beep<Ch, F>(
    config: &VerifierConfig,
    proof: &LigeritoProof,
    log_n: usize,
    target: Gf128,
    expected_initial_root: &Hash,
    early: Option<EarlyClaim<'_>>,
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
    let schedules = verifier_fold_points(config)?;
    // A proof holds its DEEP values, or none of them: the challenger then
    // has them in its stream of prover messages.
    let deep_values = deep_value_count(config, early.is_some())?;
    let deep_from_stream = proof.ood_values.is_empty() && deep_values > 0;
    let shape_ok = (deep_from_stream || proof.ood_values.len() == deep_values)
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
    if config.projected_rs {
        challenger.observe_label(prs::DOMAIN);
    }
    challenger.observe_bytes(&proof.initial_root);

    let mut cursor = Cursor {
        proof,
        deep: 0,
        tx: 0,
        fold_nonce: 0,
        deep_from_stream,
    };
    let mut claims = match early {
        Some(early) => {
            let schedule = &schedules[0];
            if early.points.len() != *schedule.last()?
                || early.answers.len() != schedule[0]
                || early.points.iter().any(|p| p.len() != log_n)
            {
                return Some(false);
            }
            DeepClaims {
                points: early.points.to_vec(),
                values: early.answers.to_vec(),
                folds: initial_k,
            }
        }
        None => verify_samples(challenger, &mut cursor, log_n, initial_k, &schedules[0])?,
    };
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
        &schedules[0],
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
            &schedules[level],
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
            &schedules[level],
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
    for (level, ctx) in level_ctxs.iter().enumerate() {
        let folded = ctx.log_msg_cols.checked_sub(yr_log_n)?;
        let window = ris.get(ctx.ris_start..ctx.ris_start + folded)?;
        let residual = if config.projected_rs {
            let rate = config.log_inv_rates[level];
            prs::radius(ctx.log_msg_cols, rate)?;
            prs::residual(ctx.log_msg_cols, rate, &ctx.queries, &ctx.alpha, window)
        } else {
            induce_sumcheck_evaluate_at_residual(
                ctx.log_msg_cols,
                &eval_sk_at_vks(ctx.log_msg_cols),
                &ctx.queries,
                &ctx.alpha,
                window,
                yr_log_n,
            )
        };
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
            // More points than one group of accumulators ([`DEEP_GROUP`]).
            (12, 4, 9),
            (13, 3, 12),
            (16, 4, 17),
            (6, 2, 11),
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
        prove_and_verify_with(m, target, |_, _| {}, tamper).1
    }

    /// A statement under the ladder of `m` bits: configs, a committed
    /// witness, a basis and their inner product.
    struct Fixture {
        prover: ProverConfig,
        verifier: VerifierConfig,
        log_n: usize,
        witness: Vec<Gf128>,
        basis: Vec<Gf128>,
        target: Gf128,
        data: crate::pcs::commit::ProverData,
        /// Level 0's samples made ahead of the opening ([`Fixture::early`]).
        early: Option<Early>,
    }

    /// An early claim with the prover's lane vectors.
    #[derive(Clone)]
    struct Early {
        points: Vec<Vec<Gf128>>,
        answers: Vec<Gf128>,
        lanes: Vec<Vec<Gf128>>,
    }

    impl Early {
        fn claim(&self) -> EarlyClaim<'_> {
            EarlyClaim {
                points: &self.points,
                answers: &self.answers,
            }
        }

        /// What a caller's transcript has to bind before the opening.
        fn bind(&self, challenger: &mut FsChallenger) {
            challenger.observe_label(b"beep-test-early");
            for point in &self.points {
                challenger.observe_f128_slice(point);
            }
            challenger.observe_f128_slice(&self.answers);
        }
    }

    impl Fixture {
        /// The ladder of `m` bits with its configs edited by `edit` (the
        /// same edit on both sides).
        fn new(
            m: usize,
            target: usize,
            edit: impl Fn(&mut Vec<usize>, &mut Vec<Vec<usize>>),
        ) -> Self {
            Self::with_ladder(test_ladder(m, target), edit)
        }

        fn with_ladder(
            security: LigeritoSecurityConfig,
            edit: impl Fn(&mut Vec<usize>, &mut Vec<Vec<usize>>),
        ) -> Self {
            let m = security.m;
            let (mut prover, mut verifier) = security.to_prover_verifier_configs().unwrap();
            edit(&mut prover.ood_samples, &mut prover.deep_points);
            edit(&mut verifier.ood_samples, &mut verifier.deep_points);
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
            let (_, data) = if prover.projected_rs {
                crate::pcs::commit::commit_prs(&witness, &params)
            } else {
                commit(&witness, &params)
            };
            Self {
                prover,
                verifier,
                log_n,
                witness,
                basis,
                target: target_value,
                data,
                early: None,
            }
        }

        /// With level 0's samples made ahead of the opening: the points
        /// drawn as a caller's verifier would draw them after the
        /// commitment, and the prover's answers and lane vectors.
        fn early(mut self) -> Self {
            let (drawn, answered) = level0_points(&self.verifier).unwrap();
            let points: Vec<Vec<Gf128>> = (0..drawn)
                .map(|i| rng_vec(7000 + i as u64, self.log_n))
                .collect();
            let (lanes, answers) =
                early_samples(&self.witness, self.prover.initial_k, &points, answered);
            self.early = Some(Early {
                points,
                answers,
                lanes,
            });
            self
        }

        fn prove(&self) -> LigeritoProof {
            let mut pc = FsChallenger::new(b"beep-test");
            if let Some(early) = &self.early {
                early.bind(&mut pc);
            }
            recursive_prover_with_basis_beep(
                &self.prover,
                &self.witness[..],
                self.basis.clone(),
                self.target,
                &self.data.codeword,
                &self.data.merkle_tree,
                None,
                self.early.as_ref().map(|early| EarlySamples {
                    claim: early.claim(),
                    lanes: &early.lanes,
                }),
                &mut pc,
            )
        }

        fn verify(&self, proof: &LigeritoProof) -> bool {
            self.verify_against(proof, self.early.as_ref())
        }

        /// Verify with `early` as the claim the caller holds.
        fn verify_against(&self, proof: &LigeritoProof, early: Option<&Early>) -> bool {
            let mut vc = FsChallenger::new(b"beep-test");
            if let Some(early) = early {
                early.bind(&mut vc);
            }
            let root = *self.data.merkle_tree.last().unwrap();
            recursive_verifier_with_basis_succinct_beep(
                &self.verifier,
                proof,
                self.log_n,
                self.target,
                &root,
                early.map(Early::claim),
                |ris, yr_log_n| {
                    let partial = partial_eval_lsb(&self.basis, ris);
                    assert_eq!(partial.len(), 1 << yr_log_n);
                    partial
                },
                &mut vc,
            )
        }
    }

    /// Prove and verify under the ladder of `m` bits with its configs
    /// edited by `edit` (the same edit on both sides), the proof edited by
    /// `tamper`: the honest proof and whether the edited one verifies.
    fn prove_and_verify_with(
        m: usize,
        target: usize,
        edit: impl Fn(&mut Vec<usize>, &mut Vec<Vec<usize>>),
        tamper: impl Fn(&mut LigeritoProof),
    ) -> (LigeritoProof, bool) {
        let fixture = Fixture::new(m, target, edit);
        let honest = fixture.prove();
        let mut proof = honest.clone();
        tamper(&mut proof);
        let ok = fixture.verify(&proof);
        (honest, ok)
    }

    /// Level 0 at `points` (its four folds), every later level at `later`
    /// (three folds each): an edit for [`prove_and_verify_with`].
    fn schedule(
        points: [usize; 4],
        later: [usize; 3],
    ) -> impl Fn(&mut Vec<usize>, &mut Vec<Vec<usize>>) {
        move |ood, deep| {
            *deep = (0..ood.len())
                .map(|l| {
                    if l == 0 {
                        points.to_vec()
                    } else {
                        later.to_vec()
                    }
                })
                .collect();
            for (o, d) in ood.iter_mut().zip(deep.iter()) {
                *o = *d.last().unwrap();
            }
        }
    }

    /// Points that enter the chain at every fold, at sizes with and without
    /// Flock's lookahead folds at level 0 (from `2^14` packed elements):
    /// honest proofs verify, and changing the value or the slope of an
    /// entering point is caught.
    #[test]
    fn points_that_enter_later_prove_and_verify() {
        for m in [20usize, 21, 23] {
            for (points, later) in [
                ([1, 2, 3, 6], [1, 2, 5]),
                ([2, 2, 6, 6], [5, 5, 5]),
                ([6, 6, 6, 6], [1, 1, 5]),
                ([1, 6, 6, 6], [2, 3, 3]),
                // More points than one group of the DEEP pass (8).
                ([2, 9, 9, 11], [1, 9, 10]),
                ([17, 17, 17, 17], [9, 9, 9]),
            ] {
                let (_, ok) = prove_and_verify_with(m, 100, schedule(points, later), |_| {});
                assert!(ok, "m = {m}, {points:?} then {later:?}");
            }
        }
        // [1, 2, 3, 6]: one answer; fold 1 one slope; fold 2 one slope, then
        // the entering point's value (index 3) and slope (index 4); ...
        let flip = |i: usize| move |p: &mut LigeritoProof| p.ood_values[i] += Gf128::ONE;
        for i in [0usize, 2, 3, 4, 7, 8] {
            for m in [20usize, 21] {
                let (_, ok) =
                    prove_and_verify_with(m, 100, schedule([1, 2, 3, 6], [1, 2, 5]), flip(i));
                assert!(!ok, "m = {m}: DEEP value {i} changed");
            }
        }
    }

    /// No `deep_points` means every fold uses all the points: the same
    /// proof as the explicit uniform schedule.
    #[test]
    fn an_empty_schedule_is_the_uniform_one() {
        for m in [20usize, 21] {
            let (explicit, ok) =
                prove_and_verify_with(m, 100, schedule([6, 6, 6, 6], [5, 5, 5]), |_| {});
            assert!(ok);
            let (implicit, ok) = prove_and_verify_with(
                m,
                100,
                |ood, deep| {
                    deep.clear();
                    for (l, o) in ood.iter_mut().enumerate() {
                        *o = if l == 0 { 6 } else { 5 };
                    }
                },
                |_| {},
            );
            assert!(ok);
            assert_eq!(explicit, implicit, "m = {m}");
            assert_eq!(
                explicit.ood_values.len(),
                30 + 20 * (explicit.recursive_roots.len())
            );
        }
    }

    /// Malformed schedules: refused by the verifier and by validation.
    #[test]
    fn malformed_schedules_are_refused() {
        for bad in [
            vec![2usize, 1, 3, 6],
            vec![1, 2, 3, 5],
            vec![0, 2, 3, 6],
            vec![1, 2, 6],
        ] {
            let edit = |ood: &mut Vec<usize>, deep: &mut Vec<Vec<usize>>| {
                if deep.is_empty() {
                    *deep = ood.iter().map(|&o| vec![o; 3]).collect();
                }
                deep[0] = bad.clone();
                ood[0] = 6;
            };
            let mut v = test_ladder(20, 100).to_prover_verifier_configs().unwrap().1;
            edit(&mut v.ood_samples, &mut v.deep_points);
            assert!(verifier_fold_points(&v).is_none(), "{bad:?}");
            assert!(deep_value_count(&v, false).is_none(), "{bad:?}");
            assert!(level0_points(&v).is_none(), "{bad:?}");
            let mut security = test_ladder(20, 100);
            security.levels[0].deep_points = bad.clone();
            security.levels[0].ood_samples = 6;
            assert!(security.validate().is_err(), "{bad:?}");
        }
        // A level of another regime takes no schedule.
        let mut johnson = test_ladder(20, 100);
        johnson.levels[0].regime = SoundnessRegime::JohnsonOod;
        assert!(johnson.validate().is_err());
    }

    /// Every single change of a proof is rejected, and none makes the
    /// verifier panic: each DEEP value, sumcheck coefficient, nonce, root
    /// and `yr` entry, one element and one hash of every opening, and
    /// every vector one entry shorter or longer. Under the ladder's own
    /// schedule and under one whose points enter at every fold.
    #[test]
    fn every_single_change_is_rejected() {
        type Edit = Box<dyn Fn(&mut LigeritoProof)>;
        let one = Gf128::ONE;
        for (m, entering, early) in [
            (20usize, false, false),
            (21, true, false),
            (20, false, true),
            (21, true, true),
        ] {
            let fixture = if entering {
                Fixture::new(m, 100, schedule([1, 2, 3, 6], [1, 2, 5]))
            } else {
                Fixture::new(m, 100, |_, _| {})
            };
            let fixture = if early { fixture.early() } else { fixture };
            let honest = fixture.prove();
            assert!(fixture.verify(&honest));
            let mut edits: Vec<(String, Edit)> = Vec::new();
            for i in 0..honest.ood_values.len() {
                edits.push((
                    format!("DEEP value {i}"),
                    Box::new(move |p| p.ood_values[i] += one),
                ));
            }
            for i in 0..honest.ood_values.len() - 1 {
                if honest.ood_values[i] != honest.ood_values[i + 1] {
                    edits.push((
                        format!("DEEP values {i} and {} swapped", i + 1),
                        Box::new(move |p| p.ood_values.swap(i, i + 1)),
                    ));
                }
            }
            for i in 0..honest.sumcheck_transcript.len() {
                // The message after the last fold is absorbed (the changed
                // transcript moves the last queries), like every other.
                edits.push((
                    format!("u_0 of message {i}"),
                    Box::new(move |p| {
                        p.sumcheck_transcript[i].u_0 += one;
                    }),
                ));
                edits.push((
                    format!("u_2 of message {i}"),
                    Box::new(move |p| {
                        p.sumcheck_transcript[i].u_2 += one;
                    }),
                ));
            }
            for i in 0..honest.fold_grinding_nonces.len() {
                edits.push((
                    format!("fold nonce {i}"),
                    Box::new(move |p| {
                        p.fold_grinding_nonces[i] ^= 1;
                    }),
                ));
            }
            for i in 0..honest.grinding_nonces.len() {
                edits.push((
                    format!("query nonce {i}"),
                    Box::new(move |p| {
                        p.grinding_nonces[i] ^= 1;
                    }),
                ));
            }
            for i in 0..honest.final_proof.yr.len() {
                edits.push((
                    format!("yr[{i}]"),
                    Box::new(move |p| p.final_proof.yr[i] += one),
                ));
            }
            edits.push(("initial root".into(), Box::new(|p| p.initial_root[0] ^= 1)));
            for i in 0..honest.recursive_roots.len() {
                edits.push((
                    format!("root {i}"),
                    Box::new(move |p| p.recursive_roots[i][31] ^= 1),
                ));
            }
            // The openings: level 0's, the recursive ones, the last.
            let openings = honest.recursive_proofs.len() + 2;
            fn opening(
                p: &mut LigeritoProof,
                which: usize,
            ) -> (&mut Vec<Vec<Gf128>>, &mut Vec<Hash>) {
                if which == 0 {
                    (
                        &mut p.initial_proof.opened_rows,
                        &mut p.initial_proof.merkle_proof,
                    )
                } else if which <= p.recursive_proofs.len() {
                    let r = &mut p.recursive_proofs[which - 1];
                    (&mut r.opened_rows, &mut r.merkle_proof)
                } else {
                    (
                        &mut p.final_proof.opened_rows,
                        &mut p.final_proof.merkle_proof,
                    )
                }
            }
            for which in 0..openings {
                edits.push((
                    format!("opening {which}: an element"),
                    Box::new(move |p| {
                        let (rows, _) = opening(p, which);
                        let (r, c) = (rows.len() / 2, rows[0].len() - 1);
                        rows[r][c] += one;
                    }),
                ));
                edits.push((
                    format!("opening {which}: a hash"),
                    Box::new(move |p| {
                        let (_, hashes) = opening(p, which);
                        let h = hashes.len() / 2;
                        hashes[h][7] ^= 0x80;
                    }),
                ));
                edits.push((
                    format!("opening {which}: a row less"),
                    Box::new(move |p| {
                        opening(p, which).0.pop();
                    }),
                ));
                edits.push((
                    format!("opening {which}: a row more"),
                    Box::new(move |p| {
                        let (rows, _) = opening(p, which);
                        let row = rows[0].clone();
                        rows.push(row);
                    }),
                ));
                edits.push((
                    format!("opening {which}: a short row"),
                    Box::new(move |p| {
                        opening(p, which).0[0].pop();
                    }),
                ));
                edits.push((
                    format!("opening {which}: a hash less"),
                    Box::new(move |p| {
                        opening(p, which).1.pop();
                    }),
                ));
                edits.push((
                    format!("opening {which}: two rows swapped"),
                    Box::new(move |p| {
                        let (rows, _) = opening(p, which);
                        if rows[0] != rows[1] {
                            rows.swap(0, 1);
                        } else {
                            rows[0][0] += Gf128::ONE;
                        }
                    }),
                ));
            }
            // Vectors one entry shorter or longer.
            edits.push((
                "a DEEP value less".into(),
                Box::new(|p| p.ood_values.truncate(p.ood_values.len() - 1)),
            ));
            edits.push((
                "a DEEP value more".into(),
                Box::new(|p| p.ood_values.push(Gf128::ZERO)),
            ));
            edits.push(("no DEEP values".into(), Box::new(|p| p.ood_values.clear())));
            edits.push((
                "a message less".into(),
                Box::new(|p| {
                    p.sumcheck_transcript
                        .truncate(p.sumcheck_transcript.len() - 1)
                }),
            ));
            edits.push((
                "a message more".into(),
                Box::new(|p| {
                    let last = *p.sumcheck_transcript.last().unwrap();
                    p.sumcheck_transcript.push(last);
                }),
            ));
            edits.push((
                "a fold nonce less".into(),
                Box::new(|p| {
                    p.fold_grinding_nonces
                        .truncate(p.fold_grinding_nonces.len() - 1);
                }),
            ));
            edits.push((
                "a fold nonce more".into(),
                Box::new(|p| p.fold_grinding_nonces.push(0)),
            ));
            edits.push((
                "a query nonce less".into(),
                Box::new(|p| p.grinding_nonces.truncate(p.grinding_nonces.len() - 1)),
            ));
            edits.push((
                "a query nonce more".into(),
                Box::new(|p| p.grinding_nonces.push(0)),
            ));
            edits.push((
                "a root less".into(),
                Box::new(|p| p.recursive_roots.truncate(p.recursive_roots.len() - 1)),
            ));
            edits.push((
                "a root more".into(),
                Box::new(|p| p.recursive_roots.push([0; 32])),
            ));
            edits.push((
                "a recursive opening less".into(),
                Box::new(|p| {
                    p.recursive_proofs.truncate(p.recursive_proofs.len() - 1);
                }),
            ));
            edits.push((
                "a recursive opening more".into(),
                Box::new(|p| {
                    let last = p.initial_proof.clone();
                    p.recursive_proofs.push(last);
                }),
            ));
            edits.push((
                "yr one entry shorter".into(),
                Box::new(|p| p.final_proof.yr.truncate(p.final_proof.yr.len() - 1)),
            ));
            edits.push((
                "yr twice as long".into(),
                Box::new(|p| {
                    let yr = p.final_proof.yr.clone();
                    p.final_proof.yr.extend(yr);
                }),
            ));
            edits.push(("yr empty".into(), Box::new(|p| p.final_proof.yr.clear())));
            assert!(edits.len() > 150, "{} edits", edits.len());
            for (what, edit) in &edits {
                let mut proof = honest.clone();
                edit(&mut proof);
                assert!(proof != honest, "m = {m}: {what} changes nothing");
                assert!(!fixture.verify(&proof), "m = {m}: {what} accepted");
            }
        }
    }

    /// Level 0's samples made ahead of the opening ([`EarlyClaim`]): honest
    /// proofs verify and carry `m_1` DEEP values fewer, and the opening is
    /// tied to the claim (its points, its answers, and whether there is one).
    #[test]
    fn early_samples_prove_and_verify() {
        for m in [20usize, 21, 23] {
            for entering in [false, true] {
                let make = || {
                    if entering {
                        Fixture::new(m, 100, schedule([2, 3, 9, 11], [1, 2, 5]))
                    } else {
                        Fixture::new(m, 100, |_, _| {})
                    }
                };
                let late = make();
                let fixture = make().early();
                let early = fixture.early.clone().unwrap();
                let (drawn, answered) = level0_points(&fixture.verifier).unwrap();
                assert_eq!((early.points.len(), early.answers.len()), (drawn, answered));
                let proof = fixture.prove();
                assert!(fixture.verify(&proof), "m = {m}, entering = {entering}");
                assert_eq!(
                    proof.ood_values.len(),
                    deep_value_count(&fixture.verifier, true).unwrap()
                );
                assert_eq!(
                    proof.ood_values.len() + answered,
                    deep_value_count(&fixture.verifier, false).unwrap()
                );
                // The answers are the message's values at the points.
                for (p, &a) in early.points.iter().zip(&early.answers) {
                    assert_eq!(mle_at(&fixture.witness, p), a);
                }
                // An opening with samples of its own is not one with an
                // early claim, nor the other way round.
                let late_proof = late.prove();
                assert!(late.verify(&late_proof));
                assert!(!fixture.verify(&late_proof));
                assert!(!late.verify(&proof));
                // Another answer, another point, or a claim of another
                // shape: each is refused.
                let changed = |edit: &dyn Fn(&mut Early)| {
                    let mut other = early.clone();
                    edit(&mut other);
                    fixture.verify_against(&proof, Some(&other))
                };
                assert!(!changed(&|e| e.answers[0] += Gf128::ONE));
                assert!(!changed(&|e| *e.answers.last_mut().unwrap() += Gf128::ONE));
                assert!(!changed(&|e| e.points[0][0] += Gf128::ONE));
                assert!(!changed(&|e| e.points[drawn - 1][m - 8] += Gf128::ONE));
                assert!(!changed(&|e| e.points.truncate(drawn - 1)));
                assert!(!changed(&|e| e.answers.truncate(answered - 1)));
                assert!(!changed(&|e| e.answers.push(Gf128::ZERO)));
                assert!(!changed(&|e| e.points[0].truncate(m - 8)));
                assert!(changed(&|_| {}));
            }
        }
    }

    /// A verifier-side challenger that holds the prover's DEEP values as a
    /// stream: [`Challenger::receive_f128`] pops and absorbs the next one.
    struct Streamed {
        inner: FsChallenger,
        values: std::collections::VecDeque<Gf128>,
    }

    impl Challenger for Streamed {
        fn observe_label(&mut self, label: &[u8]) {
            self.inner.observe_label(label);
        }
        fn observe_f128(&mut self, value: Gf128) {
            self.inner.observe_f128(value);
        }
        fn observe_f128_slice(&mut self, values: &[Gf128]) {
            self.inner.observe_f128_slice(values);
        }
        fn observe_bytes(&mut self, bytes: &[u8]) {
            self.inner.observe_bytes(bytes);
        }
        fn sample_f128(&mut self) -> Gf128 {
            self.inner.sample_f128()
        }
        fn sample_f128_vec(&mut self, n: usize) -> Vec<Gf128> {
            self.inner.sample_f128_vec(n)
        }
        fn grind_pow(&mut self, bits: u32) -> u64 {
            self.inner.grind_pow(bits)
        }
        fn verify_pow(&mut self, nonce: u64, bits: u32) -> bool {
            self.inner.verify_pow(nonce, bits)
        }
        fn hash_kind(&self) -> HashKind {
            self.inner.hash_kind()
        }
        fn receive_f128(&mut self) -> Option<Gf128> {
            let value = self.values.pop_front()?;
            self.inner.observe_f128(value);
            Some(value)
        }
    }

    /// A proof may leave its DEEP values to the challenger's stream of
    /// prover messages: it then carries none, and the verifier reads them
    /// there. A challenger with no stream refuses such a proof.
    #[test]
    fn deep_values_can_come_from_the_challengers_stream() {
        for early in [false, true] {
            let fixture = Fixture::new(21, 100, schedule([1, 2, 3, 6], [1, 2, 5]));
            let fixture = if early { fixture.early() } else { fixture };
            let proof = fixture.prove();
            assert!(fixture.verify(&proof));
            let mut bare = proof.clone();
            bare.ood_values.clear();
            assert!(!fixture.verify(&bare), "no stream to read them from");
            let verify = |proof: &LigeritoProof, values: Vec<Gf128>| {
                let mut challenger = Streamed {
                    inner: FsChallenger::new(b"beep-test"),
                    values: values.into(),
                };
                if let Some(early) = &fixture.early {
                    early.bind(&mut challenger.inner);
                }
                let root = *fixture.data.merkle_tree.last().unwrap();
                let ok = recursive_verifier_with_basis_succinct_beep(
                    &fixture.verifier,
                    proof,
                    fixture.log_n,
                    fixture.target,
                    &root,
                    fixture.early.as_ref().map(Early::claim),
                    |ris, _| partial_eval_lsb(&fixture.basis, ris),
                    &mut challenger,
                );
                (ok, challenger.values.len())
            };
            let values = proof.ood_values.clone();
            assert_eq!(verify(&bare, values.clone()), (true, 0), "early = {early}");
            // A proof with its values does not touch the stream.
            assert_eq!(verify(&proof, values.clone()), (true, values.len()));
            // Changed, missing and surplus stream values.
            for i in [0, values.len() / 2, values.len() - 1] {
                let mut changed = values.clone();
                changed[i] += Gf128::ONE;
                assert!(!verify(&bare, changed).0, "stream value {i} changed");
            }
            assert!(!verify(&bare, values[..values.len() - 1].to_vec()).0);
            assert!(!verify(&bare, Vec::new()).0);
            let mut surplus = values.clone();
            surplus.push(Gf128::ZERO);
            assert_eq!(
                verify(&bare, surplus),
                (true, 1),
                "the verifier reads what it needs"
            );
        }
    }

    /// Validation checks a BEEP level on its recomputed bits: one query
    /// fewer at level 0 leaves the declared query bits within the
    /// tolerance of the recomputed ones, and the level below its target.
    #[test]
    fn validation_checks_the_recomputed_bits() {
        let honest = beep_ladder(28, 1, 4, 3, 5, 100, 16, "blake3").unwrap();
        honest.validate().unwrap();
        let mut short = honest.clone();
        short.levels[0].queries -= 1;
        let l0 = &short.levels[0];
        let bits = beep_level_bits_of(l0, 128.0).unwrap();
        assert!((bits.query_bits - l0.expected_eps_query_bits).abs() < 0.6);
        assert!(bits.query_bits + (l0.grinding_bits as f64) < 100.0);
        let error = short.validate().unwrap_err();
        assert!(error.contains("query round"), "{error}");
        // The query round counts the batching challenges drawn with it.
        let miss = 169.0 * paper_per_query_bits(1, 0.001);
        let round = query_round_bits(1, 0.001, 169, 128.0);
        assert!(round < miss && miss - round < 1e-9);
        assert!((query_round_bits(1, 0.001, 1000, 128.0) - (128.0 - 11f64.log2())).abs() < 1e-9);
    }

    #[test]
    fn honest_proofs_verify() {
        for m in [20usize, 21, 23] {
            assert!(prove_and_verify(m, 100, |_| {}), "m = {m}");
        }
    }

    #[test]
    fn prs_binds_code_and_projected_rows_at_every_level() {
        let config = beep_prs_ladder(22, 2, 4, 100, 8, "sha256").unwrap();
        let mut fixture = Fixture::with_ladder(config, |_, _| {}).early();
        let mut proof = fixture.prove();
        assert!(fixture.verify(&proof));
        // Change just the code. Keep the root, DEEP points and query counts.
        fixture.verifier.projected_rs = false;
        assert!(!fixture.verify(&proof));
        fixture.verifier.projected_rs = true;
        proof.initial_proof.opened_rows[0][0] += Gf128::ONE;
        assert!(!fixture.verify(&proof));
        proof.initial_proof.opened_rows[0][0] += Gf128::ONE;
        proof.recursive_proofs[0].opened_rows[0][0] += Gf128::ONE;
        assert!(!fixture.verify(&proof));
        proof.recursive_proofs[0].opened_rows[0][0] += Gf128::ONE;
        proof.final_proof.opened_rows[0][0] += Gf128::ONE;
        assert!(!fixture.verify(&proof));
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
                // Each fold uses only the points it needs: the first fold
                // needs fewer than the last.
                let points = &level.deep_points;
                assert_eq!(
                    fold_points(points, level.k_recursive, level.ood_samples).as_ref(),
                    Some(points)
                );
                assert!(points[0] < level.ood_samples, "m={m} L{i}: {points:?}");
                assert!(level_deep_values(points) < (level.k_recursive + 1) * level.ood_samples);
            }
            let (p, v) = cfg.to_prover_verifier_configs().unwrap();
            assert_eq!(p.ood_samples, v.ood_samples);
            assert_eq!(p.deep_points, v.deep_points);
            assert_eq!(prover_fold_points(&p), verifier_fold_points(&v));
        }
        // 128 bits over GF(2^128): the fold rounds need grinding.
        let cfg = beep_ladder(28, 1, 4, 3, 5, 128, 16, "blake3").expect("128-bit ladder");
        assert!(cfg.levels.iter().all(|l| l.fold_grinding_bits > 0));
    }

    /// The accounting at one point, against the formula written out with
    /// the thresholds it reports.
    #[test]
    fn level_bits_match_the_theorem_at_one_point() {
        // L0 of m = 28: rate 1/2, 2^17 columns, 4 folds, eta 0.001, no fold
        // grinding, target 100: B = 2^28.
        for points in [[6usize; 4], [4, 5, 5, 6], [4, 4, 5, 6]] {
            let bits = beep_level_bits(1, 17, 4, 0.001, &points, 0, 169, 100, 128.0);
            assert_eq!(bits.fold_bits, 100.0);
            assert_eq!(bits.thresholds.len(), 3);
            let n = 2f64.powi(18);
            let big_n = 1.0 + (1.0 - 0.5f64.sqrt() - 0.001) * n;
            let l = beep_list_size(1, 17, 0.001);
            let q = 2f64.powi(128);
            // `a[j − 1]` is fold `j`'s exponent (`a[0]` unused).
            let a: Vec<f64> = std::iter::once(0.0)
                .chain(bits.thresholds.iter().map(|&x| f64::from(x)))
                .collect();
            let b = 2f64.powi(28);
            let mut total = 0.0f64;
            for j in 1..=4usize {
                let tm1 = b - (j + 1..=4).map(|i| a[i - 1].exp2() - 1.0).sum::<f64>();
                let t = tm1 + 1.0;
                let eps = (q * l).powi(3) * ((4 - j + 17) as f64 / q).powi(points[j - 1] as i32)
                    / (t * tm1 * (t - big_n));
                total += eps * (q / a[j - 1].exp2()).powi(j as i32 - 1);
            }
            total += l * l * (21.0 / q).powi(points[0] as i32) / 2.0;
            assert!(
                (bits.sample_bits + total.log2()).abs() < 1e-6,
                "{points:?}: {} vs {}",
                bits.sample_bits,
                -total.log2()
            );
            // Each fold's own exponent does at least as well as a shared one.
            for shared in 0..=28u32 {
                let model = SampleModel::new(Decoding::johnson(1, 17, 0.001), 17, 4, 128.0);
                if let Some(e) = model.sample_log(&points, &[0, shared, shared, shared], 28.0) {
                    assert!(-e <= bits.sample_bits + 1e-9);
                }
            }
        }
        // Fewer DEEP values than all six points at every fold.
        assert!(level_deep_values(&[4, 5, 5, 6]) < level_deep_values(&[6; 4]));
        assert_eq!(level_deep_values(&[4, 5, 5, 6]), 26);
        assert_eq!(level_deep_values(&[6; 4]), 30);
    }
}

#[cfg(test)]
mod print_ladders {
    use super::*;

    /// The time [`beep_ladder`] and a validation of its ladder take.
    /// `cargo test --release -p flock-core --lib time_beep_ladders -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn time_beep_ladders() {
        for m in [20usize, 28, 35] {
            let t = std::time::Instant::now();
            let cfg = beep_ladder(m, 1, 4, 3, 5, 100, 16, "blake3").unwrap();
            let solve = t.elapsed().as_secs_f64() * 1e3;
            let t = std::time::Instant::now();
            for _ in 0..10 {
                cfg.validate().unwrap();
            }
            let validate = t.elapsed().as_secs_f64() * 1e2;
            println!(
                "m={m}: beep_ladder {solve:.2} ms ({} levels), validate {validate:.3} ms",
                cfg.levels.len()
            );
        }
    }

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
                    let bits = beep_level_bits_of(lv, 128.0).unwrap();
                    let list = |v: &[usize]| {
                        v.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    };
                    let thresholds: Vec<usize> =
                        bits.thresholds.iter().map(|&a| a as usize).collect();
                    println!(
                        "LEVEL r0={r0} m={m} level={l} d={} k={} rate={} points={} schedule={} \
                         thresholds={} g={} eta={} Q={} qgrind={} target={}",
                        lv.log_msg_cols,
                        lv.log_num_interleaved,
                        lv.log_inv_rate,
                        lv.ood_samples,
                        list(&lv.deep_points),
                        list(&thresholds),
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
            let mut line = format!(
                "m={m:2} values={:3} |",
                deep_value_count(&v, false).unwrap()
            );
            for lv in &cfg.levels {
                let b = beep_level_bits_of(lv, 128.0).unwrap();
                line += &format!(
                    " d{} k{} r{} m{:?} g{} eta{} Q{} (s{:.1} f{:.1} a{:?}) |",
                    lv.log_msg_cols,
                    lv.log_num_interleaved,
                    lv.log_inv_rate,
                    lv.deep_points,
                    lv.fold_grinding_bits,
                    lv.eta.unwrap(),
                    lv.queries,
                    b.sample_bits,
                    b.fold_bits,
                    b.thresholds,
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

    /// One block of the DEEP pass (2^7 columns of 16 lanes, in L1) on one
    /// thread: nanoseconds per product of [`lane_sums`] and of the same
    /// loop on the field crate's [`Gf128PreparedAcc`] (four PMULL per
    /// product), whose sums it must equal.
    /// `cargo test --release -p flock-core --lib bench_lane_kernels -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_lane_kernels() {
        #[inline(always)]
        fn prepared<const G: usize>(
            rows: &[Gf128],
            lanes: usize,
            lane: usize,
            weights: &[PreparedGf128Mul],
            stride: usize,
        ) -> [Gf128; G] {
            let mut acc = [Gf128PreparedAcc::zero(); G];
            for (row, w) in rows.chunks_exact(lanes).zip(weights.chunks(stride)) {
                let x = row[lane];
                for (a, p) in acc.iter_mut().zip(&w[..G]) {
                    a.add_mul(&x, p);
                }
            }
            acc.map(Gf128PreparedAcc::reduce)
        }
        const LANES: usize = 16;
        const COLS: usize = 128;
        let rows = rng_vec(3, LANES * COLS);
        for g in [1usize, 4, 6, 8] {
            let table = rng_vec(7 + g as u64, COLS * g);
            let old: Vec<PreparedGf128Mul> =
                table.iter().map(|&w| PreparedGf128Mul::new(w)).collect();
            let new: Vec<Factor> = table.iter().map(|&w| Factor::new(w)).collect();
            macro_rules! run {
                ($f:ident, $w:expr) => {{
                    let mut out = vec![Gf128::ZERO; LANES * g];
                    let mut best = f64::INFINITY;
                    for _ in 0..4000 {
                        let t = std::time::Instant::now();
                        for lane in 0..LANES {
                            let slot = &mut out[lane * g..][..g];
                            match g {
                                1 => slot.copy_from_slice(&$f::<1>(&rows, LANES, lane, $w, g)),
                                4 => slot.copy_from_slice(&$f::<4>(&rows, LANES, lane, $w, g)),
                                6 => slot.copy_from_slice(&$f::<6>(&rows, LANES, lane, $w, g)),
                                _ => slot.copy_from_slice(&$f::<8>(&rows, LANES, lane, $w, g)),
                            }
                        }
                        best = best.min(t.elapsed().as_secs_f64() * 1e9);
                        std::hint::black_box(&out);
                    }
                    (best / (LANES * COLS * g) as f64, out)
                }};
            }
            let (before, a) = run!(prepared, &old);
            let (now, b) = run!(lane_sums, &new);
            assert_eq!(a, b, "the two kernels agree");
            println!(
                "{g} points: lane_sums {now:.3} ns/product, Gf128PreparedAcc {before:.3} ns/product"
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
