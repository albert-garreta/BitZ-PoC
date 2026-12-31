//! Checked Ligerito-only policy. Enclosing protocols own their security target;
//! this module never reads process environment or configures another PCS.

use super::*;

/// Geometry and decoding bound, independent of the enclosing security budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LigeritoSelection {
    /// Historical rate-1/2 UDR with fold grinding.
    ValidatedUdr,
    CustomJohnson {
        log_inv_rate: usize,
        initial_k: usize,
    },
    /// [`Self::CustomJohnson`] with every Ligerito challenge in GF(2^256)
    /// (`field = "f256"`): the field-size terms of the analysis (proximity
    /// gaps, OOD binding, Round 0) gain 128 bits, so the Johnson regime
    /// reaches 128-bit targets. Profile `ext:r:k`.
    CustomJohnsonExt {
        log_inv_rate: usize,
        initial_k: usize,
    },
    CustomUdr {
        log_inv_rate: usize,
        initial_k: usize,
        fold_grinding: bool,
    },
    /// BEEP-Ligerito ([`flock_core::pcs::ligerito::beep`]): the ladder shape
    /// of [`Self::CustomJohnson`], every level folded with DEEP samples
    /// drawn once before its folds, with no fold-challenge MCA term and no
    /// per-level OOD binding. Level 0's samples are drawn in Round 0, right
    /// after the commitment, where they also bind it: the ladder has no
    /// out-of-domain point of its own
    /// ([`crate::ligerito_flock::DeepRoundShape`]). Profile `beep:r:k`
    /// (`beep` = `beep:1:4`).
    Beep {
        log_inv_rate: usize,
        initial_k: usize,
    },
    /// BEEP v2 over projected Reed–Solomon codes at every level.
    /// Profile `beep-prs:r:k`, with the same initial geometry as `beep:r:k`.
    BeepPrs {
        log_inv_rate: usize,
        initial_k: usize,
    },
    Embedded(ligerito::LigeritoProfile),
}

impl LigeritoSelection {
    pub const JOHNSON: Self = Self::CustomJohnson {
        log_inv_rate: 1,
        initial_k: 4,
    };
    pub const MATCHED_UDR: Self = Self::CustomUdr {
        log_inv_rate: 1,
        initial_k: 4,
        fold_grinding: true,
    };
    pub const BEEP: Self = Self::Beep {
        log_inv_rate: 1,
        initial_k: 4,
    };

    pub const BEEP_PRS: Self = Self::BeepPrs {
        log_inv_rate: 1,
        initial_k: 4,
    };

    /// Existing higher-target standalone profiles keep their historical policy.
    /// Composed 100-bit protocols explicitly choose JOHNSON for their components.
    pub const fn for_target(target: usize) -> Self {
        if target == 100 {
            Self::JOHNSON
        } else {
            Self::ValidatedUdr
        }
    }

    pub fn parse(request: &str, target: usize) -> Result<Self, String> {
        let request = request.trim();
        match request {
            "johnson" => return Ok(Self::JOHNSON),
            "beep" => return Ok(Self::BEEP),
            "beep-prs" => return Ok(Self::BEEP_PRS),
            "udr" | "legacy-udr" => return Ok(Self::ValidatedUdr),
            "slim" => return Ok(Self::Embedded(ligerito::LigeritoProfile::Slim)),
            "slim3" => return Ok(Self::Embedded(ligerito::LigeritoProfile::Slim3)),
            "fast" => return Ok(Self::Embedded(ligerito::LigeritoProfile::Fast)),
            "secure" => return Ok(Self::Embedded(ligerito::LigeritoProfile::Secure)),
            _ => {}
        }
        let parts: Vec<_> = request.split(':').collect();
        if !(3..=4).contains(&parts.len())
            || !matches!(
                parts[0],
                "custom" | "ext" | "udr" | "udrg" | "beep" | "beep-prs"
            )
        {
            return Err(format!(
                "unknown Ligerito profile {request:?}; use custom:1:4, ext:1:4, beep:1:4, beep-prs:1:4 or udrg:1:4"
            ));
        }
        let parse = |part: &str| {
            part.parse::<usize>()
                .map_err(|_| format!("invalid Ligerito profile {request:?}"))
        };
        let log_inv_rate = parse(parts[1])?;
        let initial_k = parse(parts[2])?;
        if parts.len() == 4 && parse(parts[3])? != target {
            return Err(format!(
                "Ligerito profile target conflicts with the enclosing {target}-bit component budget"
            ));
        }
        Ok(if parts[0] == "custom" {
            Self::CustomJohnson {
                log_inv_rate,
                initial_k,
            }
        } else if parts[0] == "ext" {
            Self::CustomJohnsonExt {
                log_inv_rate,
                initial_k,
            }
        } else if parts[0] == "beep-prs" {
            Self::BeepPrs {
                log_inv_rate,
                initial_k,
            }
        } else if parts[0] == "beep" {
            Self::Beep {
                log_inv_rate,
                initial_k,
            }
        } else {
            Self::CustomUdr {
                log_inv_rate,
                initial_k,
                fold_grinding: parts[0] == "udrg",
            }
        })
    }

    pub fn name(self) -> String {
        match self {
            Self::ValidatedUdr => "udrg:1:4".into(),
            Self::CustomJohnson {
                log_inv_rate,
                initial_k,
            } => format!("custom:{log_inv_rate}:{initial_k}"),
            Self::CustomJohnsonExt {
                log_inv_rate,
                initial_k,
            } => format!("ext:{log_inv_rate}:{initial_k}"),
            Self::Beep {
                log_inv_rate,
                initial_k,
            } => format!("beep:{log_inv_rate}:{initial_k}"),
            Self::BeepPrs {
                log_inv_rate,
                initial_k,
            } => format!("beep-prs:{log_inv_rate}:{initial_k}"),
            Self::CustomUdr {
                log_inv_rate,
                initial_k,
                fold_grinding,
            } => {
                format!(
                    "{}:{log_inv_rate}:{initial_k}",
                    if fold_grinding { "udrg" } else { "udr" }
                )
            }
            Self::Embedded(profile) => format!("{profile:?}").to_lowercase(),
        }
    }

    pub fn resolve(self, packed_vars: usize, target: usize) -> Result<ResolvedLigerito, String> {
        let m = packed_vars
            .checked_add(LOG_PACKING)
            .ok_or("Ligerito dimension overflow")?;
        if !(20..=35).contains(&m) || !(64..=128).contains(&target) {
            return Err(format!(
                "unsupported Ligerito configuration: committed-bit exponent {m}, target {target}; require m=20..35 and target=64..128"
            ));
        }
        let mut security = match self {
            Self::ValidatedUdr => try_udr_config_impl(m, 1, 4, Some(target), true)?,
            Self::CustomJohnson {
                log_inv_rate,
                initial_k,
            } => {
                validate_geometry(packed_vars, log_inv_rate, initial_k)?;
                try_custom_johnson_config_bits(m, log_inv_rate, initial_k, Some(target))?
            }
            Self::CustomJohnsonExt {
                log_inv_rate,
                initial_k,
            } => {
                validate_geometry(packed_vars, log_inv_rate, initial_k)?;
                try_custom_johnson_ladder_bits_in(m, log_inv_rate, initial_k, 3, 5, Some(target), "f256")?
            }
            Self::Beep {
                log_inv_rate,
                initial_k,
            } => {
                validate_geometry(packed_vars, log_inv_rate, initial_k)?;
                try_beep_ladder(m, log_inv_rate, initial_k, 3, 5, target)?
            }
            Self::BeepPrs {
                log_inv_rate,
                initial_k,
            } => {
                validate_geometry(packed_vars, log_inv_rate, initial_k)?;
                ligerito::beep::beep_prs_ladder(
                    m,
                    log_inv_rate,
                    initial_k,
                    target,
                    beep_query_grinding(m)?,
                    "blake3",
                )?
            }
            Self::CustomUdr {
                log_inv_rate,
                initial_k,
                fold_grinding,
            } => {
                validate_geometry(packed_vars, log_inv_rate, initial_k)?;
                try_udr_config_impl(m, log_inv_rate, initial_k, Some(target), fold_grinding)?
            }
            Self::Embedded(profile) => {
                let source = ligerito::embedded_security_config(m, profile)
                    .ok_or_else(|| format!("no embedded {profile:?} Ligerito profile for m={m}"))?;
                let config = LigeritoSecurityConfig::from_toml_str(source)?;
                if config.target_security_bits != target {
                    return Err(
                        "embedded Ligerito target conflicts with the enclosing component budget"
                            .into(),
                    );
                }
                config
            }
        };
        security.hash = "blake3".into();
        security.validate()?;
        let ood_bits = ood_round_bits(&security, packed_vars);
        // Both list-decoding regimes run Round 0 on the commitment: an
        // out-of-domain point for a Johnson ladder, level 0's DEEP samples
        // for a BEEP ladder.
        let list_decoding = security.levels.iter().any(|level| {
            matches!(
                level.regime,
                SoundnessRegime::JohnsonOod | SoundnessRegime::Beep | SoundnessRegime::BeepPrs
            )
        });
        if list_decoding != ood_bits.is_some() || ood_bits.is_some_and(|bits| !bits.is_finite()) {
            return Err("Ligerito regime and Round-0 collision accounting disagree".into());
        }
        let (prover, verifier) = security.to_prover_verifier_configs()?;
        let digest =
            *blake3::hash(&bincode::serialize(&security).map_err(|error| error.to_string())?)
                .as_bytes();
        Ok(ResolvedLigerito {
            selection: self,
            security,
            prover,
            verifier,
            ood_bits,
            digest,
        })
    }
}

fn validate_geometry(packed_vars: usize, rate: usize, initial_k: usize) -> Result<(), String> {
    if !(1..=10).contains(&rate) || initial_k == 0 || initial_k >= packed_vars {
        return Err(
            "Ligerito requires inverse-rate exponent 1..10 and 1 <= initial_k < packed variables"
                .into(),
        );
    }
    Ok(())
}

/// One validated source of truth for commitment, opening, OOD and reporting.
#[derive(Clone, Debug)]
pub struct ResolvedLigerito {
    selection: LigeritoSelection,
    security: LigeritoSecurityConfig,
    prover: LigProverConfig,
    verifier: LigVerifierConfig,
    ood_bits: Option<f64>,
    digest: [u8; 32],
}

impl ResolvedLigerito {
    pub fn selection(&self) -> LigeritoSelection {
        self.selection
    }
    pub fn security(&self) -> &LigeritoSecurityConfig {
        &self.security
    }
    pub fn prover(&self) -> &LigProverConfig {
        &self.prover
    }
    pub fn verifier(&self) -> &LigVerifierConfig {
        &self.verifier
    }
    pub fn ood_bits(&self) -> Option<f64> {
        self.ood_bits
    }
    /// Whether the challenges live in GF(2^256) (`field = "f256"`, the
    /// `ext:` profiles): the opening runs [`flock_core::pcs::ligerito::ext`].
    pub fn extension(&self) -> bool {
        self.security.field == "f256"
    }
    /// Whether the ladder is a BEEP ladder: the opening runs
    /// [`flock_core::pcs::ligerito::beep`].
    pub fn beep(&self) -> bool {
        ligerito::beep::is_beep(&self.security)
    }
    /// The shape of the ladder's Round 0 when it is a BEEP ladder's (level
    /// 0's DEEP samples); `None` for every other ladder.
    pub fn deep_round(&self) -> Option<super::DeepRoundShape> {
        super::DeepRoundShape::of(&self.security)
    }
    pub fn round0(&self, target: u32) -> Result<Option<OodRoundParams>, String> {
        self.ood_bits
            .map(|bits| {
                let grinding_bits = (target as f64 - bits).ceil().max(0.) as u32;
                if grinding_bits > crate::piop::spartan::profile::MAX_DERIVED_GRINDING_BITS {
                    return Err("Round 0 exceeds the 24-bit derived grinding cap".into());
                }
                Ok(OodRoundParams {
                    grinding_bits,
                    extension: self.extension(),
                    deep: self.deep_round(),
                })
            })
            .transpose()
    }
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
    /// Version the enclosing transcript and bind the actual resolved policy
    /// before any OOD, projection or PIOP challenge.
    pub fn bind(&self, transcript: &mut impl Transcript) {
        transcript.absorb_slice(b"bitz/ligerito-policy/early-ood/v1");
        transcript.absorb_slice(&self.digest);
    }
    /// Complete machine-readable identity. OOD work belongs to the enclosing
    /// protocol budget, which may exceed the native opener target.
    pub fn report(&self, requested: &str, ood: Option<OodRoundParams>) -> serde_json::Value {
        serde_json::json!({
            "requested_profile": requested.trim(), "resolved_profile": self.selection.name(),
            "regime": if self.prover.projected_rs { "beep-prs" } else if self.beep() { "beep" } else if self.ood_bits.is_some() { "johnson" } else { "udr" },
            "target_bits": self.security.target_security_bits,
            "protocol_version": "bitz/ligerito-policy/early-ood/v1",
            "configuration_fingerprint": self.digest.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "outer_ood": ood.is_some(), "outer_ood_grinding_bits": ood.map(|p| p.grinding_bits),
            "outer_ood_raw_bits": self.ood_bits,
            "recursive_ood": self.prover.ood_samples, "configuration": self.security,
        })
    }

    /// Hex framing keeps JSON string whitespace intact in key=value output.
    pub fn encode_report(report: &serde_json::Value) -> String {
        serde_json::to_vec(report)
            .expect("JSON value")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn decode_report(encoded: &str) -> Result<serde_json::Value, String> {
        if !encoded.len().is_multiple_of(2) || !encoded.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("invalid Ligerito identity encoding".into());
        }
        let bytes = (0..encoded.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&encoded[i..i + 2], 16).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let report = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Self::validate_report(&report)?;
        Ok(report)
    }

    /// Reject missing, historical, or internally inconsistent result identities.
    /// Resolve again from the recorded selection instead of trusting a label.
    pub fn validate_report(report: &serde_json::Value) -> Result<(), String> {
        let config: LigeritoSecurityConfig =
            serde_json::from_value(report["configuration"].clone()).map_err(|e| e.to_string())?;
        let requested = report["requested_profile"]
            .as_str()
            .ok_or("missing requested profile")?;
        let resolved = LigeritoSelection::parse(requested, config.target_security_bits)?
            .resolve(config.log_n, config.target_security_bits)?;
        let ood = if report["outer_ood"] == true {
            let grinding_bits = report["outer_ood_grinding_bits"]
                .as_u64()
                .ok_or("missing OOD grinding")?;
            if grinding_bits > 24 {
                return Err("OOD grinding exceeds the derived cap".into());
            }
            Some(OodRoundParams {
                grinding_bits: grinding_bits as u32,
                extension: resolved.extension(),
                deep: resolved.deep_round(),
            })
        } else {
            None
        };
        if ood.is_some() != resolved.ood_bits().is_some()
            || resolved.report(requested, ood) != *report
        {
            return Err("inconsistent Ligerito result identity".into());
        }
        Ok(())
    }

    pub fn into_configs(self) -> ((LigProverConfig, LigVerifierConfig), Option<f64>) {
        ((self.prover, self.verifier), self.ood_bits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_profile_selection() {
        assert_eq!(
            LigeritoSelection::parse("custom:1:4", 100).unwrap(),
            LigeritoSelection::JOHNSON
        );
        assert_eq!(
            LigeritoSelection::parse("udrg:1:4:106", 106).unwrap(),
            LigeritoSelection::MATCHED_UDR
        );
        for invalid in [
            "",
            "typo",
            "custom:3",
            "custom:3:4:100:extra",
            "custom:x:4",
            "custom:3:4:99",
        ] {
            assert!(LigeritoSelection::parse(invalid, 100).is_err(), "{invalid}");
        }
    }

    #[test]
    fn production_geometry_and_ood_are_resolved_together() {
        for m in 20..=35 {
            for selection in [LigeritoSelection::JOHNSON, LigeritoSelection::MATCHED_UDR] {
                let resolved = selection.resolve(m - LOG_PACKING, 100).unwrap();
                assert_eq!(resolved.prover().initial_k, 4);
                assert_eq!(resolved.prover().log_inv_rates[0], 1);
                assert_eq!(resolved.prover().merkle_hash, HashKind::Blake3);
                assert_eq!(
                    resolved.ood_bits().is_some(),
                    selection == LigeritoSelection::JOHNSON
                );
                resolved.security().validate().unwrap();
            }
        }
        assert!(LigeritoSelection::JOHNSON.resolve(12, 100).is_err());
        assert!(LigeritoSelection::JOHNSON.resolve(29, 100).is_err());
        assert!(LigeritoSelection::JOHNSON.resolve(20, 128).is_err());
    }

    #[test]
    fn beep_prs_profiles_bind_the_code_and_recompute_the_bounds() {
        let prs = LigeritoSelection::BEEP_PRS;
        assert_eq!(LigeritoSelection::parse("beep-prs", 100).unwrap(), prs);
        assert_eq!(LigeritoSelection::parse(&prs.name(), 100).unwrap(), prs);
        assert!(LigeritoSelection::parse("beep-prs:1:4:128", 100).is_err());
        assert!(
            LigeritoSelection::parse("beep-prs:1:8", 100)
                .unwrap()
                .resolve(13, 100)
                .is_err()
        );
        assert!(
            LigeritoSelection::parse("beep-prs:4:1", 100)
                .unwrap()
                .resolve(28, 100)
                .is_err()
        );
        for target in [100, 128] {
            for m in 20..=35 {
                for rate in [1, 3] {
                    let selection = LigeritoSelection::BeepPrs {
                        log_inv_rate: rate,
                        initial_k: 4,
                    };
                    let r = selection.resolve(m - LOG_PACKING, target).unwrap();
                    assert!(r.beep() && r.prover().projected_rs && r.verifier().projected_rs);
                    assert_eq!(r.security().final_block.yr_log_n, 5);
                    assert_eq!(r.round0(target as u32).unwrap().unwrap().grinding_bits, 0);
                    for level in &r.security().levels {
                        assert_eq!(level.regime, SoundnessRegime::BeepPrs);
                        assert_eq!(level.eta, None);
                        let bits = ligerito::beep::beep_level_bits_of(level, 128.0).unwrap();
                        let n = 1usize << (level.log_msg_cols + level.log_inv_rate);
                        assert_eq!(bits.list_size, 8.0);
                        assert!(bits.sample_bits >= target as f64);
                        let miss = (1.0 - bits.delta_n / n as f64).powi(level.queries as i32);
                        assert!(miss <= 2f64.powi(level.grinding_bits as i32 - target as i32));
                    }
                }
            }
        }
        let r = prs.resolve(15, 100).unwrap();
        let base = LigeritoSelection::BEEP.resolve(15, 100).unwrap();
        assert_ne!(r.digest(), base.digest());
        assert!(r.prover().queries[0] < base.prover().queries[0]);
        let mut bad = r.security().clone();
        bad.levels[1] = base.security().levels[1].clone();
        assert!(bad.validate().is_err());
        let mut bad = r.security().clone();
        bad.levels[0].queries = 1;
        assert!(bad.validate().is_err());
        let mut bad = r.security().clone();
        bad.analysis_version = ligerito::beep::BEEP_ANALYSIS.into();
        assert!(bad.validate().is_err());
    }

    /// `beep`, `beep:r:k[:target]` select BEEP ladders; at every supported
    /// size the ladder resolves with DEEP points at every level and the
    /// Johnson ladder's shape, and its Round 0 is level 0's DEEP samples,
    /// with no proof of work at the ladder's target (at 128 bits too, where
    /// an out-of-domain point would need more than the cap allows).
    #[test]
    fn beep_ladders_resolve_at_every_size() {
        assert_eq!(
            LigeritoSelection::parse("beep", 100).unwrap(),
            LigeritoSelection::BEEP
        );
        assert_eq!(
            LigeritoSelection::parse("beep:1:4", 100).unwrap(),
            LigeritoSelection::BEEP
        );
        assert_eq!(
            LigeritoSelection::parse("beep:3:4:100", 100).unwrap(),
            LigeritoSelection::Beep {
                log_inv_rate: 3,
                initial_k: 4
            }
        );
        assert_eq!(LigeritoSelection::BEEP.name(), "beep:1:4");
        assert!(LigeritoSelection::parse("beep:1", 100).is_err());
        for m in 20..=35 {
            let beep = LigeritoSelection::BEEP
                .resolve(m - LOG_PACKING, 100)
                .unwrap();
            let johnson = LigeritoSelection::JOHNSON
                .resolve(m - LOG_PACKING, 100)
                .unwrap();
            assert!(beep.beep() && !johnson.beep());
            // Round 0: level 0's DEEP samples, their bits the level's
            // sampling round's, no grinding; none of it for a Johnson ladder.
            let level0 = &beep.security().levels[0];
            let shape = beep.deep_round().expect("a BEEP ladder's round");
            assert_eq!(shape.points as usize, level0.ood_samples);
            assert_eq!(shape.answered as usize, level0.deep_points[0]);
            assert_eq!(shape.folds as usize, level0.k_recursive);
            assert_eq!(beep.ood_bits(), level0.paper_predicted_ood_bits());
            assert!(beep.ood_bits().unwrap() >= 100.0, "m={m}");
            assert_eq!(
                beep.round0(100).unwrap(),
                Some(OodRoundParams {
                    grinding_bits: 0,
                    extension: false,
                    deep: Some(shape)
                }),
                "m={m}"
            );
            assert_eq!(johnson.deep_round(), None);
            assert_eq!(johnson.round0(100).unwrap().unwrap().deep, None);
            assert!(beep.prover().ood_samples.iter().all(|&points| points >= 1));
            // Each fold uses only the DEEP points it needs: the first fold of
            // a level fewer than the last.
            let schedules =
                flock_core::pcs::ligerito::beep::prover_fold_points(beep.prover()).unwrap();
            assert!(
                schedules
                    .iter()
                    .all(|level| level[0] < level[level.len() - 1]),
                "m={m}: {schedules:?}"
            );
            assert_eq!(beep.prover().recursive_ks, johnson.prover().recursive_ks);
            assert_eq!(beep.prover().log_inv_rates, johnson.prover().log_inv_rates);
            assert_eq!(
                beep.report("beep", beep.round0(100).unwrap())["regime"],
                "beep"
            );
            beep.security().validate().unwrap();
        }
        // Rate 1/8 resolves too.
        LigeritoSelection::parse("beep:3:4", 100)
            .unwrap()
            .resolve(21, 100)
            .unwrap();
        // At 128 bits the round still needs no grinding: level 0 draws the
        // points its target takes. An out-of-domain point at that level's
        // slack would be 2^-97 or worse there (`C(L, 2)·2^vars/2^128`),
        // more grinding than the 24-bit cap allows. (Below 2^22 bits the
        // ladder's last level has too few positions for its queries at 128
        // bits, and no ladder resolves.)
        for m in [22usize, 24, 28] {
            let beep = LigeritoSelection::BEEP
                .resolve(m - LOG_PACKING, 128)
                .unwrap();
            let round = beep.round0(128).unwrap().expect("a BEEP ladder's round");
            assert_eq!(round.grinding_bits, 0, "m={m}");
            assert!(round.deep.is_some() && beep.ood_bits().unwrap() >= 128.0);
            let level0 = &beep.security().levels[0];
            let list = 1.0 / (2.0 * level0.eta.unwrap() * 0.5f64.sqrt());
            let point_bits = 128.0 - (list * (list - 1.0) / 2.0).log2() - (m - LOG_PACKING) as f64;
            assert!(128.0 - point_bits > 24.0, "m={m}: {point_bits}");
        }
    }
}
