use super::{PreparedSha256Ecdsa, Result, error};
use crate::{
    ligerito_flock::{OodRoundParams, grinding_plan::GrindingPlan},
    piop::spartan::{grinding::Difficulty, profile::log2_prime_count_lower_bound},
};

/// Soundness bound and grinding difficulty for a Fiat–Shamir challenge block.
/// A block may draw several field elements; repeated rounds with the same
/// bound and difficulty share one entry (for example, `outer-round`).
#[derive(Clone, Debug)]
pub struct ChallengeSecurity {
    /// Block identifier, such as `outer-round` or `prime+tau`, absorbed into
    /// the transcript together with its grinding difficulty and occurrence bound.
    pub label: String,
    /// Probability bound `e` for any soundness error in one occurrence,
    /// summing the block's bad events before grinding.
    pub failure_probability_bound: f64,
    /// Proof-of-work difficulty `g` per occurrence, rounded up to whole bits:
    /// about `2^g` nonce trials; zero disables grinding.
    pub grinding_bits: u32,
    /// The difficulty as executed and bound into the transcript:
    /// `grinding_bits` whole bits for every block but `round1-prime`, which
    /// asks for exactly the bits it lacks in steps of 1/64 bit. The modeled
    /// economic security is `-log2(e)` plus this difficulty.
    pub difficulty: Difficulty,
    /// Occurrence bound `n` per proof, e.g. the number of outer sumcheck rounds.
    /// This entry contributes `n * e` to the statistical failure bound.
    pub max_occurrences: usize,
}

/// Security accounting and grinding settings derived from the prepared relation
/// and Ligerito configuration. The prover and verifier use the same settings.
/// Economic security includes grinding and is capped at 128 bits for BLAKE3;
/// statistical security uses the union bound without grinding.
#[derive(Clone, Debug)]
pub struct Sha256EcdsaSecurity {
    /// Requested economic security `prepared.lambda`, in bits, used to size grinding.
    /// The statistical security of the complete proof is computed separately.
    pub target: u32,
    /// Bounds, difficulties, and occurrence counts used by both security metrics.
    /// Repeated rounds share entries; vector order is the transcript's accounting
    /// order, not the order in which challenges are sampled.
    pub blocks: Vec<ChallengeSecurity>,
    /// Grinding bits before sampling the projection modulus `q` and the outer
    /// sumcheck's equality-test point. Corresponds to `prime+tau` in `blocks`.
    pub(crate) initial: u32,
    /// Grinding bits after the outer terminal claims, before sampling the matrix
    /// batching scalar, linear-equation row point, and linear batching weight.
    /// Corresponds to `rho+sigma+gamma` in `blocks`.
    pub(crate) batch: u32,
    /// Grinding bits before each outer sumcheck round challenge, after absorbing
    /// its round polynomial. Corresponds to `outer-round` in `blocks`.
    pub(crate) outer: u32,
    /// Grinding bits before each inner sumcheck round challenge, after absorbing
    /// its round polynomial. Corresponds to `inner-round` in `blocks`.
    pub(crate) inner: u32,
    /// The exact native challenge schedule executed by the terminal opening.
    pub(crate) native: crate::bitz::grinding::Schedule,
    /// Per-block grinding settings for Ligerito's folding, introduction, and query
    /// challenges. Their security entries appear in `blocks` with a `flock/` prefix.
    pub(crate) flock: std::sync::Arc<GrindingPlan>,
    /// Grinding settings for the initial out-of-domain evaluation in Johnson mode.
    /// Its claim is bound just after the commitment and checked at the final opening.
    /// `None` in unique-decoding mode; corresponds to `step0:ood-draw` in `blocks`.
    pub(crate) ood: Option<OodRoundParams>,
    /// Proof of work before Round 1's prime `q_2` under a reduced modulus
    /// (Strategy 2), after the prover's integer claim value: the one large
    /// search of such a proof, so its difficulty is the bits the draw lacks
    /// rather than the next whole number. Corresponds to `round1-prime` in
    /// `blocks`; zero otherwise.
    pub(crate) round1: Difficulty,
}

/// Rigorous lower bound on `log2` of the number of primes in `[min, max]`
/// (`17 <= min < max`): `π(max) − π(min) >= max/ln max − 1.25506·min/ln min`
/// (Rosser–Schoenfeld: `π(x) > x/ln x` for `x >= 17`, `π(x) < 1.25506·x/ln x`
/// for `x > 1`).
pub(crate) fn log2_prime_count_between(min: u128, max: u128) -> f64 {
    let (lo, hi) = (min as f64, max as f64);
    let count = hi / hi.ln() - 1.25506 * lo / lo.ln();
    assert!(count > 1.0, "prime-count bound needs a wide interval");
    count.log2()
}

impl Sha256EcdsaSecurity {
    /// The existing zero-work wire envelope is independent of report layout.
    /// It binds a conservative count while the report lists executed stages.
    pub(crate) fn wire_blocks(&self, mut emit: impl FnMut(&str, u32, usize)) {
        let unchanged = !self.native.has_work() && self.native.coordinate_count() <= 4096;
        let mut envelope = false;
        for block in &self.blocks {
            if unchanged && block.label.starts_with("bitz/") {
                if !envelope { emit("forest-and-bridge", 0, 4096); envelope = true; }
            } else { emit(&block.label, block.difficulty.wire(), block.max_occurrences); }
        }
    }

    /// Computes modeled attack work in bits: `min(128, min_i(-log2(e_i) + g_i))`.
    /// Here `e_i = blocks[i].failure_probability_bound` and `g_i = blocks[i].difficulty`.
    /// Repetition counts do not enter this per-block economic model.
    pub fn compute_economic_security_bits(&self) -> f64 {
        self.blocks
            .iter()
            .map(|b| -b.failure_probability_bound.log2() + b.difficulty.bits())
            .fold(128., f64::min)
    }
    /// Computes statistical security in bits: `-log2(sum_i n_i * e_i)`.
    /// Here `e_i = blocks[i].failure_probability_bound` and `n_i = blocks[i].max_occurrences`.
    /// The sum is a union bound on failure probability, excluding grinding.
    pub fn compute_statistical_security_bits(&self) -> f64 {
        -self
            .blocks
            .iter()
            .map(|b| b.failure_probability_bound * b.max_occurrences as f64)
            .sum::<f64>()
            .log2()
    }
    /// Builds failure bounds and grinding settings for projection, batching,
    /// sumcheck, and opening challenges from the relation and Ligerito config.
    /// For target `T = prepared.lambda` and raw failure bound `e_i`, each block gets
    /// `g_i = max(native_i, 0, ceil(T + log2(e_i)))` grinding bits, giving
    /// `-log2(e_i) + g_i >= T` in the per-block economic model.
    /// `native_i` is the configured Ligerito grinding, or zero for other blocks.
    /// Round 1's prime draw rounds `T + log2(e_i)` up to 1/64 bit instead.
    /// Rejects requirements above 32 bits, or 24 bits for the initial OOD round.
    /// Repetition bounds are recorded for the separate statistical union bound.
    pub(crate) fn allocate_grinding_budget(prepared: &PreparedSha256Ecdsa) -> Result<Self> {
        let mut blocks = Vec::new();
        let mut add = |label: &str, error: f64, count: usize| -> Result<u32> {
            let bits = (f64::from(prepared.lambda) + error.log2()).ceil().max(0.) as u32;
            if bits > 32 {
                return Err(super::error(format!("{label} exceeds 32-bit grinding cap")));
            }
            blocks.push(ChallengeSecurity {
                label: label.into(),
                failure_probability_bound: error,
                grinding_bits: bits,
                difficulty: Difficulty::from_bits(bits),
                max_occurrences: count,
            });
            Ok(bits)
        };
        let bits = prepared.modulus_bits();
        let q_inv = 2f64.powi(1 - bits as i32);
        let divisors = prepared.local.defect_bits / (bits - 1);
        let bad_prime = f64::from(divisors) * 2f64.powf(-log2_prime_count_lower_bound(bits));
        // The maximum all-row arity keeps the two benchmark modes on one schedule.
        let max_outer = (256 * prepared.compressions() + prepared.local.rows())
            .next_power_of_two()
            .ilog2() as usize;
        let initial = add("prime+tau", bad_prime + max_outer as f64 * q_inv, 1)?;
        let batch = add(
            "rho+sigma+gamma",
            (prepared.linear_vars() + 3) as f64 * q_inv,
            1,
        )?;
        let outer = add(
            "outer-round",
            3. * q_inv,
            prepared.outer_sumcheck_num_vars(),
        )?;
        let inner = add(
            "inner-round",
            2. * q_inv,
            prepared.h_layout.row_vars + prepared.h_layout.col_vars,
        )?;
        // Round 1 (Strategy 2): a wrong integer value `T` passes only if `q_2`
        // divides `T − T*`, with `|T − T*| <= cells·(q_1 − 1)^2 <
        // 2^{claim bits + 2·bits}`; at most `⌊that / log2 min⌋` primes of the
        // interval divide it.
        let round1 = if prepared.reduce_modulus {
            let (min, max) = prepared.round1_interval();
            let defect = prepared.opening_claim_bits() as u32 + 2 * bits;
            let divisors = defect / (127 - min.leading_zeros());
            let error = f64::from(divisors) * 2f64.powf(-log2_prime_count_between(min, max));
            let difficulty = Difficulty::at_least(f64::from(prepared.lambda) + error.log2());
            if difficulty.ceil_bits() > 32 {
                return Err(super::error("round1-prime exceeds 32-bit grinding cap"));
            }
            blocks.push(ChallengeSecurity {
                label: "round1-prime".into(),
                failure_probability_bound: error,
                grinding_bits: difficulty.ceil_bits(),
                difficulty,
                max_occurrences: 1,
            });
            difficulty
        } else {
            Difficulty::ZERO
        };
        let ligerito = prepared.ligerito_configuration();
        let mut geometry = if let Some(chained) = &prepared.bitz {
            let shape = chained.geometry.shape().map_err(|e| error(format!("native geometry: {e:?}")))?;
            crate::bitz::grinding::Geometry {
                integer: Some((shape.log_rows(), shape.log_columns())),
                binary: Some((shape.log_rows(), shape.log_columns())), ring: true, ood: false,
            }
        } else {
            crate::bitz::grinding::Geometry::opening(&prepared.h_layout, &prepared.f_layout, false)
        };
        // A split modulus folds the claim on the block-diagonal doubling of
        // its grid ([`crate::bitz::split`]): one more row and column variable.
        if prepared.split_modulus {
            geometry.integer = geometry.integer.map(|(rows, columns)| (rows + 1, columns + 1));
        }
        geometry.ood = ligerito.ood_bits().is_some();
        let policy = crate::bitz::grinding::Policy::new(Some(prepared.lambda), 0, 0).map_err(error)?;
        let native = crate::bitz::grinding::Schedule::new(policy, geometry).map_err(error)?;
        blocks.extend(native.terms().map(|term| ChallengeSecurity {
            label: term.stage.name().into(),
            failure_probability_bound: 2f64.powf(-term.raw_bits()),
            grinding_bits: term.grinding_bits,
            difficulty: Difficulty::from_bits(term.grinding_bits),
            max_occurrences: term.occurrences,
        }));
        let ood = ligerito
            .ood_bits()
            .map(|bits| {
                let work = (f64::from(prepared.lambda) - bits).ceil().max(0.) as u32;
                if work > 24 {
                    return Err(error("Round-0 exceeds the 24-bit derived cap"));
                }
                blocks.push(ChallengeSecurity {
                    label: "step0:ood-draw".into(),
                    failure_probability_bound: 2f64.powf(-bits),
                    grinding_bits: work,
                    difficulty: Difficulty::from_bits(work),
                    max_occurrences: 1,
                });
                Ok(OodRoundParams {
                    grinding_bits: work,
                    extension: ligerito.extension(),
                    // A BEEP ladder has no atomic work plan, so none gets
                    // this far (`GrindingPlan::resolve` below refuses it).
                    deep: None,
                })
            })
            .transpose()?;
        let flock = std::sync::Arc::new(GrindingPlan::resolve(ligerito.security(), prepared.lambda).map_err(error)?);
        for b in &flock.blocks {
            blocks.push(ChallengeSecurity {
                label: format!("flock/{}", b.label),
                failure_probability_bound: b.raw_error,
                grinding_bits: b.bits,
                difficulty: Difficulty::from_bits(b.bits),
                max_occurrences: 1,
            });
        }
        Ok(Self {
            target: prepared.lambda,
            blocks,
            initial,
            batch,
            outer,
            inner,
            native,
            flock,
            ood,
            round1,
        })
    }
}

impl PreparedSha256Ecdsa {
    pub fn security(&self) -> Result<Sha256EcdsaSecurity> {
        Sha256EcdsaSecurity::allocate_grinding_budget(self)
    }
}
