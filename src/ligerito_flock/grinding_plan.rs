//! Transcript-independent work budgets for the pinned Flock challenge blocks.
use flock_core::pcs::ligerito;

/// Consecutive challenge draws covered by one grinding requirement.
#[derive(Clone, Debug)]
pub(crate) struct ChallengeBlock {
    pub label: String,
    pub native_bits: Option<u32>,
    pub raw_error: f64,
    pub bits: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct GrindingPlan {
    pub blocks: Vec<ChallengeBlock>,
    pub(super) source: [u8; 32],
}

impl GrindingPlan {
    pub(crate) fn matches(&self, config: &ligerito::LigeritoSecurityConfig) -> bool {
        bincode::serialize(config)
            .is_ok_and(|bytes| self.source == *blake3::hash(&bytes).as_bytes())
    }

    #[cfg(test)]
    pub(crate) fn scripted(blocks: Vec<ChallengeBlock>) -> Self {
        Self {
            blocks,
            source: [0; 32],
        }
    }

    pub fn resolve(config: &ligerito::LigeritoSecurityConfig, target: u32) -> Result<Self, String> {
        config.validate()?;
        let source =
            *blake3::hash(&bincode::serialize(config).map_err(|e| e.to_string())?).as_bytes();
        let mut blocks: Vec<ChallengeBlock> = Vec::new();
        // One draw's collision error over the config's challenge field.
        let log_q = ligerito::analysis_log_q(&config.field)?;
        let gf_error = 2f64.powf(-log_q);
        for (level, params) in config.levels.iter().enumerate() {
            if params.fold_grinding_bits > 32 || params.grinding_bits > 32 {
                return Err("native Flock work exceeds the 32-bit grinding cap".into());
            }
            let beep = params.regime.is_beep();
            let (pg, query) = params.paper_predicted_bits_at(log_q);
            if !pg.is_finite() || !query.is_finite() {
                return Err("nonfinite Flock soundness bound".into());
            }
            let folds = if level == 0 {
                config.initial_k
            } else {
                params.k_recursive
            };
            for round in 0..folds {
                // BEEP uses the same work at every fold. Flock's other
                // openers taper the native work by one bit per fold.
                let native = if beep {
                    params.fold_grinding_bits as u32
                } else {
                    (params.fold_grinding_bits as u32).saturating_sub(round as u32)
                };
                // Johnson: the row union shrinks by one bit per round (the taper's
                // justification). Unique decoding: every round carries the same term.
                let raw = match params.regime {
                    ligerito::SoundnessRegime::JohnsonOod => pg + round as f64,
                    ligerito::SoundnessRegime::Udr
                    | ligerito::SoundnessRegime::Beep
                    | ligerito::SoundnessRegime::BeepPrs => pg,
                };
                let error = 2f64.powf(-raw) + 2. * gf_error;
                // BEEP observes the DEEP slopes between beta and the
                // first fold. Only the other openers can share this block.
                if !beep && level > 0 && round == 0 && native == 0 {
                    let last = blocks.last_mut().ok_or("missing introduce block")?;
                    last.raw_error += error;
                    last.label.push_str("+fold0");
                } else {
                    blocks.push(ChallengeBlock {
                        label: format!("fold/{level}/{round}"),
                        native_bits: (native > 0).then_some(native),
                        raw_error: error,
                        bits: 0,
                    });
                }
            }
            // The next root and its answers precede this level's queries.
            if let Some(next) = config.levels.get(level + 1) {
                if beep {
                    // One batch of DEEP points per commitment. Level zero
                    // was sampled before the PIOP and is charged in Round 0.
                    let bits = next
                        .paper_predicted_ood_bits_at(log_q)
                        .ok_or("missing BEEP sampling bound")?;
                    blocks.push(ChallengeBlock {
                        label: format!("deep/{}", level + 1),
                        native_bits: None,
                        raw_error: 2f64.powf(-bits),
                        bits: 0,
                    });
                } else if next.ood_samples > 0 {
                    // Each Johnson OOD answer is an observation. Its beta
                    // shares a block with the following sample's coordinates.
                    let mut single = next.clone();
                    single.ood_samples = 1;
                    let ood_bits = single
                        .paper_predicted_ood_bits_at(log_q)
                        .ok_or("OOD without a Johnson bound")?;
                    if !ood_bits.is_finite() {
                        return Err("nonfinite Flock OOD bound".into());
                    }
                    let collision = 2f64.powf(-ood_bits);
                    for sample in 0..next.ood_samples {
                        if sample == 0 {
                            blocks.push(ChallengeBlock {
                                label: format!("ood/{}/{sample}", level + 1),
                                native_bits: None,
                                raw_error: collision,
                                bits: 0,
                            });
                        } else {
                            let block = blocks.last_mut().ok_or("missing OOD beta block")?;
                            block.raw_error += collision;
                            block
                                .label
                                .push_str(&format!("+ood/{}/{sample}", level + 1));
                        }
                        blocks.push(ChallengeBlock {
                            label: format!("ood-beta/{}/{sample}", level + 1),
                            native_bits: None,
                            raw_error: gf_error,
                            bits: 0,
                        });
                    }
                }
            }
            // The BEEP query bound already includes batching. For the other
            // openers charge alpha and, in the final query block, beta here.
            let mut query_error = 2f64.powf(-query);
            if !beep {
                let alpha_vars = params
                    .queries
                    .checked_next_power_of_two()
                    .ok_or("Flock query count overflows")?
                    .ilog2();
                let beta = u32::from(level + 1 == config.levels.len());
                query_error += f64::from(alpha_vars + beta) * gf_error;
            }
            blocks.push(ChallengeBlock {
                label: format!("queries/{level}"),
                native_bits: Some(params.grinding_bits as u32),
                raw_error: query_error,
                bits: 0,
            });
            if level + 1 < config.levels.len() {
                blocks.push(ChallengeBlock {
                    label: format!("introduce/{level}"),
                    native_bits: None,
                    raw_error: gf_error,
                    bits: 0,
                });
            }
        }
        for block in &mut blocks {
            if !block.raw_error.is_finite() || block.raw_error <= 0. {
                return Err(format!("{} has an invalid error bound", block.label));
            }
            let work = (f64::from(target) + block.raw_error.log2()).ceil().max(0.);
            if !work.is_finite() || work > 32. {
                return Err(format!("{} exceeds the 32-bit grinding cap", block.label));
            }
            block.bits = work as u32;
            block.bits = block.bits.max(block.native_bits.unwrap_or(0));
            if block.bits > 32 {
                return Err(format!("{} exceeds the 32-bit grinding cap", block.label));
            }
        }
        Ok(Self { blocks, source })
    }
}
