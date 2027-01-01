//! BitZ openings for the shared relation protocol.
//!
//! The Spartan prefix binds the statement, prime, PIOP, and terminal claim.
//! The opening forks that transcript and proves the bitified row/column
//! functional through `crate::bitz`. Direct and virtual relations share
//! checked PCS construction and the concrete opening proof below.
//!
//! Johnson ladders bind Round 0 before the prime draw; its claim is batched
//! into the final binary opening. Native challenges use the profile's explicit
//! grinding schedule, while Flock retains its own challenge stream and work.

use flock_core::merkle::HashKind;
use flock_core::pcs::ligerito::{LigeritoProfile, LigeritoSecurityConfig};

use crate::{
    ligerito_flock::{
        FlockCommitHint, LigeritoSelection, OodRound, ResolvedLigerito, ood_round_bits,
    },
    pcs::IntegerMatrixLayout,
    piop::spartan::profile::IopSecurityProfile,
    transcript::traits::Transcript,
    bitz::{
        BitZParams, BitZProver, BitZVerifier, LinearClaim, Root, Shape, WINDOW,
        pcs::Pcs as BitzPcs,
        transcript::{Proof as BitzTranscriptProof, build_prover, build_verifier},
    },
};
use flock_core::pcs::commit::Commitment;

use super::{
    ClaimFrame, Opener, PreparedRelation, PreparedRelationPrefix, Proof, ProtocolError,
    ReductionProof, RelationSpec, bind_claim_frame, bind_prover_statement, bind_verifier_statement,
    bitify, bitz_generator, check_proof_kernel, grind_and_absorb_in_domain, instantiate_profile,
    lookup, packed_variables, piop_wrap_bits, prove_piop, prove_piop_with, sample_mod_q,
    step50_accepts_lift, step50_integer_lift, step50_reduce, validate_bit_rows,
    validate_commitment, verify_and_absorb_in_domain, verify_piop, verify_piop_with,
};

/// The session tag of the forked BitZ transcript.
const SESSION: &[u8] = b"bitz/bitz-opener/v1";
/// The session tag of a lookup relation's joint discharge.
const LOOKUP_SESSION: &[u8] = b"bitz/bitz-opener/lookup-joint/v1";

/// Which Ligerito ladder the BitZ opener commits and opens under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitZLigerito {
    /// BitZ as shipped: flock's embedded `fast` ladder for the size (a
    /// 100-bit Johnson ladder, rate 1/2, `k = 4`, query and fold grinding).
    Fast,
    /// One of the crate's resolved selections at the profile's target
    /// (`udr:<r>:<k>` validated unique decoding, `udrg:<r>:<k>` the same
    /// with fold grinding; a Johnson `custom:<r>:<k>` ladder, which
    /// [`BitZOpener::prepare`] pairs with the crate's Round 0).
    Selected(LigeritoSelection),
}

impl BitZLigerito {
    /// `fast`, or any selection [`LigeritoSelection::parse`] accepts.
    pub fn parse(request: &str, target: usize) -> Result<Self, String> {
        match request.trim() {
            "fast" | "bitz" => Ok(Self::Fast),
            other => LigeritoSelection::parse(other, target).map(Self::Selected),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Self::Fast => "fast".to_string(),
            Self::Selected(selection) => selection.name(),
        }
    }
}

/// The BitZ opener of one relation: the shape, the parameters gate and the
/// PCS under the selected ladder.
#[derive(Clone, Debug)]
pub struct BitZOpener {
    layout: IntegerMatrixLayout,
    shape: Shape,
    pcs: BitzPcs,
    ligerito: BitZLigerito,
    security: LigeritoSecurityConfig,
    /// The ladder's identity, bound with the statement.
    digest: [u8; 32],
    /// A resolved selection as the crate's own opener carries it (`None`
    /// for BitZ's `fast` ladder): its policy digest is bound after the
    /// statement, before Round 0.
    resolved: Option<ResolvedLigerito>,
    /// `log₂` of the packed message (`m − 7`): the Round-0 point's arity.
    packed_vars: usize,
    /// Round 0's bits before its grinding ([`ood_round_bits`]) and, for a
    /// BEEP ladder, its shape: computed once, here (a BEEP ladder's bits
    /// take a search over the analysis' thresholds, too long to repeat in
    /// every proof and verification).
    round_0: (Option<f64>, Option<crate::ligerito_flock::DeepRoundShape>),
}

impl BitZOpener {
    /// For a relation's committed layout (word width one only: BitZ commits
    /// bits) and a ladder at `target_bits`.
    pub fn new(
        layout: IntegerMatrixLayout,
        ligerito: BitZLigerito,
        target_bits: usize,
    ) -> Result<Self, ProtocolError> {
        let shape = Shape::new(layout.row_vars, layout.col_vars)
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ shape: {error:?}")))?;
        let (pcs, security, digest, resolved) = match ligerito {
            BitZLigerito::Fast => {
                let pcs = BitzPcs::new(&shape, HashKind::Blake3).map_err(|error| {
                    ProtocolError::LigeritoConfig(format!("BitZ pcs: {error:?}"))
                })?;
                let source = flock_core::pcs::ligerito::embedded_security_config(
                    shape.log_bits(),
                    LigeritoProfile::Fast,
                )
                .ok_or_else(|| ProtocolError::LigeritoConfig("no embedded fast ladder".into()))?;
                let mut security = LigeritoSecurityConfig::from_toml_str(source)
                    .map_err(ProtocolError::LigeritoConfig)?;
                security.hash = "blake3".to_owned();
                let digest = *blake3::hash(source.as_bytes()).as_bytes();
                (pcs, security, digest, None)
            }
            BitZLigerito::Selected(selection) => {
                let resolved = selection
                    .resolve(packed_variables(&layout)?, target_bits)
                    .map_err(ProtocolError::LigeritoConfig)?;
                let pcs =
                    BitzPcs::with_security(&shape, resolved.security(), LigeritoProfile::Fast)
                        .map_err(|error| {
                            ProtocolError::LigeritoConfig(format!("BitZ pcs: {error:?}"))
                        })?;
                let (security, digest) = (resolved.security().clone(), resolved.digest());
                (pcs, security, digest, Some(resolved))
            }
        };
        let policy = crate::bitz::grinding::Policy::new(
            Some(u32::try_from(target_bits).map_err(|_| ProtocolError::UnsupportedProfile)?),
            0,
            0,
        )
        .map_err(|_| ProtocolError::UnsupportedProfile)?;
        let packed_vars = packed_variables(&layout)?;
        let round_0 = (
            ood_round_bits(&security, packed_vars),
            crate::ligerito_flock::DeepRoundShape::of(&security),
        );
        Ok(Self {
            layout,
            shape,
            pcs: pcs.with_native_policy(policy),
            ligerito,
            security,
            digest,
            resolved,
            packed_vars,
            round_0,
        })
    }

    /// The prefix and the opener of a relation together: the profile's
    /// security parameters adopt the ladder's Round-0 accounting (the
    /// out-of-domain sample and its grinding for a Johnson ladder; nothing
    /// in unique decoding), so [`prove`] runs Round 0 exactly as the
    /// crate's own opener does ([`super::PreparedRelation::with_ligerito`]),
    /// and drop the forest and ring-switch grinding the scheme does not run
    /// (a profile those bare terms cannot reach, `λ ≥ 127`, is refused;
    /// design-only schedules excepted, as at instantiation).
    pub fn prepare<P: IopSecurityProfile, S: RelationSpec>(
        spec: S,
        ligerito: BitZLigerito,
        target_bits: usize,
    ) -> Result<(PreparedRelationPrefix<S>, Self), ProtocolError> {
        spec.validate_geometry()?;
        let mut opener = Self::new(spec.committed_layout(), ligerito, target_bits)?;
        let mut security = instantiate_profile::<P, S>(&spec)?;
        security.adopt_ood_round(opener.ood_bits(), opener.deep_round())?;
        security.adopt_native_opening(super::relation_native_geometry(&spec))?;
        opener.pcs = opener.pcs.with_native_policy(security.native_policy()?);
        let prefix = PreparedRelationPrefix::with_security(spec, security)?;
        Ok((prefix, opener))
    }

    /// The theorem's Round-0 collision bound at the ladder's level 0
    /// ([`ood_round_bits`]); `None` in unique decoding (no round). For a
    /// BEEP ladder, the bits of level 0's DEEP sampling round, which is its
    /// Round 0 ([`Self::deep_round`]).
    pub fn ood_bits(&self) -> Option<f64> {
        self.round_0.0
    }

    /// The shape of a BEEP ladder's Round 0 (level 0's DEEP samples);
    /// `None` for every other ladder.
    pub fn deep_round(&self) -> Option<crate::ligerito_flock::DeepRoundShape> {
        self.round_0.1
    }

    pub fn layout(&self) -> &IntegerMatrixLayout {
        &self.layout
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    pub fn ligerito(&self) -> BitZLigerito {
        self.ligerito
    }

    /// The ladder the opener runs.
    pub fn security(&self) -> &LigeritoSecurityConfig {
        &self.security
    }

    pub fn pcs(&self) -> &BitzPcs {
        &self.pcs
    }

    /// The opener configuration the statement binding covers: a resolved
    /// selection as [`super::PreparedRelation::with_ligerito`] carries it
    /// (its policy digest bound after the statement, before Round 0; its
    /// configurations are the ones the scheme runs), and BitZ's `fast`
    /// ladder as its prover and verifier configurations (no policy digest
    /// of the crate's kind).
    pub fn opener(&self) -> Opener {
        match &self.resolved {
            Some(resolved) => Opener::Resolved(resolved.clone()),
            None => Opener::Custom {
                prover: Some(self.pcs.prover_config().clone()),
                verifier: Some(self.pcs.verifier_config().clone()),
            },
        }
    }

    /// Commits the per-column bit rows (the layout every relation's
    /// `f2z_bit_rows` produces) under the ladder's level 0.
    pub fn commit(&self, rows: Vec<Vec<u64>>) -> Result<FlockCommitHint, ProtocolError> {
        validate_bit_rows(&self.layout, &rows)?;
        let (_, hint) = self
            .pcs
            .commit(&self.shape, rows)
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ commit: {error:?}")))?;
        validate_commitment(&self.layout, &hint.commitment, self.pcs.prover_config())?;
        Ok(hint)
    }

    /// The parameters under the runtime prime (their gate: the fold bound).
    fn params(&self, q: u128) -> Result<BitZParams, ProtocolError> {
        BitZParams::new(self.shape, q, bitz_generator())
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ parameters: {error:?}")))
    }

    /// Round 0 as it runs under `ood` (the executed parameters): the
    /// collision bound (for a BEEP ladder, the bits of level 0's DEEP
    /// sampling round) plus that grinding, the profile's `step0:ood-draw`
    /// term; `None` when no round runs.
    fn round_0_bits(&self, ood: Option<crate::ligerito_flock::OodRoundParams>) -> Option<f64> {
        Some(self.ood_bits()? + f64::from(ood?.grinding_bits))
    }

    /// The round-by-round accounting of the opening: the ladder's weakest
    /// level (its paper-predicted proximity-gap and query terms with their
    /// grinding), Round 0 under the parameters the proof runs (`ood`: a
    /// relation's `prefix.security().ood`, which [`Self::prepare`] adopts at
    /// the profile's λ) and the `GF(2^128)` floor of every other draw.
    pub fn opening_bits(
        &self,
        ood: Option<crate::ligerito_flock::OodRoundParams>,
    ) -> (f64, &'static str) {
        // Round 0 runs exactly for a list-decoding ladder (Johnson, BEEP);
        // any other pairing is inconsistent (as a Ligerito report is,
        // `validate_report`), and nothing is credited.
        if self.ood_bits().is_some() != ood.is_some() {
            return (0.0, "round 0 inconsistent with the ladder");
        }
        let mut weakest = (f64::INFINITY, "ligerito");
        for level in &self.security.levels {
            let (pg, query) = level.paper_predicted_bits();
            // The level's weakest fold round (a unique-decoding level's last
            // round keeps `k − 1` bits less than `fold_grinding_bits`).
            let pg = pg + crate::ligerito_flock::weakest_fold_round_grinding(level) as f64;
            let query = query + level.grinding_bits as f64;
            if pg < weakest.0 {
                weakest = (pg, "ligerito proximity gap");
            }
            if query < weakest.0 {
                weakest = (query, "ligerito queries");
            }
            // A BEEP level's DEEP sampling round (no grinding covers it).
            if level.regime.is_beep()
                && let Some(samples) = level.paper_predicted_ood_bits()
                && samples < weakest.0
            {
                weakest = (samples, "ligerito DEEP samples");
            }
        }
        // Round 0 (a Johnson ladder's out-of-domain point, a BEEP ladder's
        // level-0 DEEP samples): its bound plus its grinding.
        if let Some(bits) = self.round_0_bits(ood) {
            if bits < weakest.0 {
                weakest = (bits, "round 0 (ood collision)");
            }
        }
        // Every other draw is a GF(2^128) challenge: the crate's floor.
        let floor = 126.4;
        if floor < weakest.0 {
            weakest = (floor, "GF(2^128) floor");
        }
        weakest
    }

    /// The ladder's identity.
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

/// The BitZ opening: the forked transcript's narg string and hints, and
/// the crate's Round-0 messages when the ladder runs the round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitZOpeningProof {
    pub transcript: BitzTranscriptProof,
    pub ood: Option<OodRound>,
}

impl BitZOpeningProof {
    /// Both streams, each with a `u64` length, then the Round-0 messages:
    /// a tag byte (0 = no round, 1 = round, 2 = round over GF(2^256), 3 = a
    /// BEEP ladder's round), `y` (16 bytes; 32 for tag 2, base coordinate
    /// first; for tag 3 a `u16` count and that many 16-byte answers) and
    /// the grinding nonce (a presence byte, then 8 bytes).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            16 + self.transcript.narg_string.len() + self.transcript.hints.len() + 26,
        );
        for stream in [&self.transcript.narg_string, &self.transcript.hints] {
            bytes.extend_from_slice(&(stream.len() as u64).to_le_bytes());
            bytes.extend_from_slice(stream);
        }
        match &self.ood {
            None => bytes.push(0),
            Some(round) => {
                if round.deep.is_empty() {
                    bytes.push(if round.y_ext.is_some() { 2 } else { 1 });
                    bytes.extend_from_slice(&round.y.to_bytes());
                    if let Some(y_ext) = round.y_ext {
                        bytes.extend_from_slice(&y_ext.to_bytes());
                    }
                } else {
                    let count = u16::try_from(round.deep.len()).expect("a round's DEEP answers");
                    bytes.push(3);
                    bytes.extend_from_slice(&count.to_le_bytes());
                    for answer in &round.deep {
                        bytes.extend_from_slice(&answer.to_bytes());
                    }
                }
                match round.nonce {
                    None => bytes.push(0),
                    Some(nonce) => {
                        bytes.push(1);
                        bytes.extend_from_slice(&nonce.to_le_bytes());
                    }
                }
            }
        }
        bytes
    }

    pub fn ood(&self) -> Option<&OodRound> {
        self.ood.as_ref()
    }
}

impl BitZOpeningProof {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut at = 0usize;
        let mut read = |len: Option<usize>| -> Option<Vec<u8>> {
            let len = match len {
                Some(len) => len,
                None => {
                    let end = at.checked_add(8)?;
                    let word = bytes.get(at..end)?.try_into().ok()?;
                    let len = usize::try_from(u64::from_le_bytes(word)).ok()?;
                    at = end;
                    len
                }
            };
            // A declared length past the end is a truncation, not an overflow.
            let end = at.checked_add(len)?;
            let stream = bytes.get(at..end)?.to_vec();
            at = end;
            Some(stream)
        };
        let narg = read(None)?;
        let hints = read(None)?;
        let ood = match read(Some(1))?[0] {
            0 => None,
            tag @ (1..=3) => {
                let mut y = field::Gf128::ZERO;
                let mut y_ext = None;
                let mut deep = Vec::new();
                if tag == 3 {
                    let count = u16::from_le_bytes(read(Some(2))?.try_into().ok()?);
                    if count == 0 {
                        return None;
                    }
                    for _ in 0..count {
                        deep.push(field::Gf128::from_bytes(read(Some(16))?.try_into().ok()?));
                    }
                } else {
                    y = field::Gf128::from_bytes(read(Some(16))?.try_into().ok()?);
                    if tag == 2 {
                        y_ext = Some(field::Gf128::from_bytes(read(Some(16))?.try_into().ok()?));
                    }
                }
                let nonce = match read(Some(1))?[0] {
                    0 => None,
                    1 => Some(u64::from_le_bytes(read(Some(8))?.try_into().ok()?)),
                    _ => return None,
                };
                Some(OodRound {
                    y,
                    y_ext,
                    nonce,
                    deep,
                })
            }
            _ => return None,
        };
        (at == bytes.len()).then_some(Self {
            transcript: BitzTranscriptProof {
                narg_string: narg,
                hints,
            },
            ood,
        })
    }
}

/// The fork's instance tag: 32 bytes squeezed from the outer transcript
/// after the terminal boundary.
pub(crate) fn fork_tag<T: Transcript>(transcript: &mut T) -> [u8; 32] {
    let low: u128 = transcript.get_challenge();
    let high: u128 = transcript.get_challenge();
    let mut tag = [0u8; 32];
    tag[..16].copy_from_slice(&low.to_le_bytes());
    tag[16..].copy_from_slice(&high.to_le_bytes());
    tag
}

/// The modulus of the runtime prime context as a word.
pub(crate) fn modulus_u128(prime: &field::FpCtx<2>) -> u128 {
    let words = prime.modulus().as_words();
    u128::from(words[0]) | (u128::from(words[1]) << 64)
}

/// The bitified functional as BitZ's claim: dense row weights, the column
/// table, the adjusted target.
pub(crate) fn linear_claim(
    params: &BitZParams,
    opening: &bitify::BitifiedClaim,
    table: &bitify::BlockTable,
    arith: &field::FpCtx<2>,
) -> Result<LinearClaim, ProtocolError> {
    let rows = bitify::dense_row_weights(opening, table, arith)?;
    let columns = bitify::column_weights(opening, arith)?;
    LinearClaim::new(params, rows, columns, opening.claimed)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))
}

fn check_native_policy<S: RelationSpec>(
    prefix: &PreparedRelationPrefix<S>,
    opener: &BitZOpener,
) -> Result<(), ProtocolError> {
    if opener.pcs.native_policy() != prefix.security.native_policy()? {
        return Err(ProtocolError::UnsupportedProfile);
    }
    Ok(())
}

/// Proves the relation, the bitified claim discharged through BitZ.
pub fn prove<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    opener: &BitZOpener,
    witness: &S::Witness,
    hint: &FlockCommitHint,
) -> Result<Proof, ProtocolError> {
    if prefix.params() != *opener.layout() {
        return Err(ProtocolError::RelationWitnessLayoutMismatch);
    }
    check_native_policy(prefix, opener)?;
    prove_direct(
        transcript,
        prefix,
        &opener.opener(),
        opener.pcs(),
        &opener.digest(),
        witness,
        hint,
    )
}

pub(super) fn prove_direct<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    configuration: &Opener,
    pcs: &BitzPcs,
    digest: &[u8; 32],
    witness: &S::Witness,
    hint: &FlockCommitHint,
) -> Result<Proof, ProtocolError> {
    let spec = prefix.layout();
    // The direct discharge only: the claim of a relation with a virtual map
    // is about the derived grid, not the committed one.
    if spec.map().is_some() {
        return Err(ProtocolError::UnsupportedDischarge);
    }
    // Lookup relations open jointly with their multiplicities ([`prove_lookup`]).
    if spec.lookup().is_some() {
        return Err(ProtocolError::UnsupportedLookup);
    }
    spec.check_witness(witness)?;
    validate_bit_rows(&prefix.params(), hint.rows())?;
    validate_commitment(&prefix.params(), &hint.commitment, pcs.prover_config())?;
    // The statement, a resolved ladder's policy digest and Round 0, as the
    // runner binds them; then the session and the ladder's identity (the
    // `fast` ladder's only digest: it has no policy digest).
    let (binding, ood) = bind_prover_statement(transcript, prefix, configuration, hint)?;
    transcript.absorb_slice(SESSION);
    transcript.absorb_slice(digest);
    let proved = prove_piop(transcript, prefix, witness, &binding)?;
    let prime = &proved.prime;

    let _step5 = tracing::info_span!("step5:open_prove").entered();
    let params = opening_params(&prefix.params(), modulus_u128(prime))?;
    let claim = {
        let _scope = tracing::info_span!("step5:bitz-claim").entered();
        linear_claim(&params, &proved.opening, &proved.table, prime)?
    };
    let ood = ood.opening_claim(transcript, hint);
    let tag = fork_tag(transcript);
    let mut state = build_prover(SESSION, &tag);
    state.public_message(&proved.bridge_digest);
    BitZProver::new(params, WINDOW)
        .prove(
            &claim,
            pcs,
            hint,
            &mut state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ prove: {error:?}")))?;
    Ok(Proof::from_parts(
        proved.messages,
        None,
        BitZOpeningProof {
            transcript: state.finish(),
            ood: ood.map(|claim| claim.round),
        },
    ))
}

/// The direct discharge of a lookup relation: the multiplicities are
/// committed after the prime ([`lookup::prove_phase`]), and the relation's
/// claim and the multiplicity claim are opened jointly
/// ([`lookup::prove_opening`]). The opener is the relation's resolved
/// selection at the joint size ([`super::PreparedRelation::with_ligerito`]).
pub(super) fn prove_lookup<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    configuration: &Opener,
    witness: &S::Witness,
    hint: &FlockCommitHint,
) -> Result<Proof, ProtocolError> {
    let spec = prefix.layout();
    let lookup_spec = spec.lookup().ok_or(ProtocolError::UnsupportedLookup)?;
    if spec.map().is_some() {
        return Err(ProtocolError::UnsupportedDischarge);
    }
    let resolved = configuration.resolved().ok_or(ProtocolError::UnsupportedLookup)?;
    let geometry = lookup::LookupGeometry::new(spec, lookup_spec, resolved.prover())?;
    spec.check_witness(witness)?;
    validate_bit_rows(&prefix.params(), hint.rows())?;
    geometry.validate(0, &hint.commitment)?;
    let (binding, ood) = bind_prover_statement(transcript, prefix, configuration, hint)?;
    transcript.absorb_slice(LOOKUP_SESSION);
    transcript.absorb_slice(&resolved.digest());
    let grinding = spec
        .schedule()
        .piop_grinding
        .then(|| piop_wrap_bits(&prefix.security));
    let (proved, lookup) = prove_piop_with(transcript, prefix, witness, &binding, |t, prime, claim| {
        lookup::prove_phase(
            t,
            spec,
            lookup_spec,
            &geometry,
            &prefix.security,
            grinding,
            witness,
            prime,
            claim,
        )
    })?;
    let _step5 = tracing::info_span!("step5:open_prove").entered();
    let main_ood = ood.opening_claim(transcript, hint);
    let (main_gkr, lookup_proof) = lookup::prove_opening(
        transcript,
        &geometry,
        resolved,
        &prefix.security,
        &prefix.params(),
        hint,
        main_ood.as_ref(),
        &proved,
        lookup,
    )?;
    Ok(Proof::from_parts(
        proved.messages,
        None,
        BitZOpeningProof {
            transcript: main_gkr,
            ood: main_ood.map(|claim| claim.round),
        },
    )
    .with_lookup(lookup_proof))
}

/// Verifies a BitZ-discharged proof.
pub fn verify<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    opener: &BitZOpener,
    commitment: &Commitment,
    proof: &Proof,
) -> Result<(), ProtocolError> {
    if prefix.params() != *opener.layout() {
        return Err(ProtocolError::RelationWitnessLayoutMismatch);
    }
    check_native_policy(prefix, opener)?;
    verify_direct(
        transcript,
        prefix,
        &opener.opener(),
        opener.pcs(),
        &opener.digest(),
        commitment,
        proof,
    )
}

pub(super) fn verify_direct<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    configuration: &Opener,
    pcs: &BitzPcs,
    digest: &[u8; 32],
    commitment: &Commitment,
    proof: &Proof,
) -> Result<(), ProtocolError> {
    if prefix.layout().map().is_some() {
        return Err(ProtocolError::UnsupportedDischarge);
    }
    if prefix.layout().lookup().is_some() {
        return Err(ProtocolError::UnsupportedLookup);
    }
    if proof.lookup().is_some() {
        return Err(ProtocolError::LookupProofShape);
    }
    check_proof_kernel(prefix.layout().kernel(), &proof.prefix.spartan)?;
    let binding_config = configuration.binding_config()?;
    validate_commitment(&prefix.params(), commitment, &binding_config)?;
    let (binding, ood) = bind_verifier_statement(
        transcript,
        prefix,
        configuration,
        commitment,
        proof.bitz().ood(),
    )?;
    transcript.absorb_slice(SESSION);
    transcript.absorb_slice(digest);
    let verified = verify_piop(transcript, prefix, &binding, proof.prefix())?;
    let prime = &verified.prime;

    let _step5 = tracing::info_span!("step5:open_verify").entered();
    let params = opening_params(&prefix.params(), modulus_u128(prime))?;
    let claim = linear_claim(&params, &verified.opening, &verified.table, prime)?;
    let opening = proof.bitz();
    let ood = ood
        .opening_claim(
            transcript,
            packed_variables(&prefix.params())?,
            opening.ood(),
        )
        .map_err(ProtocolError::Bitz)?;
    let tag = fork_tag(transcript);
    let mut state = build_verifier(SESSION, &tag, &opening.transcript);
    state.public_message(&verified.bridge_digest);
    BitZVerifier::new(params, WINDOW)
        .verify(
            &claim,
            pcs,
            Root(commitment.root),
            state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ verify: {error:?}")))?;
    Ok(())
}

/// [`prove_lookup`]'s verifier.
pub(super) fn verify_lookup<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prefix: &PreparedRelationPrefix<S>,
    configuration: &Opener,
    commitment: &Commitment,
    proof: &Proof,
) -> Result<(), ProtocolError> {
    let spec = prefix.layout();
    let lookup_spec = spec.lookup().ok_or(ProtocolError::UnsupportedLookup)?;
    if spec.map().is_some() {
        return Err(ProtocolError::UnsupportedDischarge);
    }
    let lookup_proof = proof.lookup().ok_or(ProtocolError::LookupProofShape)?;
    if proof.reduction.is_some() {
        return Err(ProtocolError::LookupProofShape);
    }
    check_proof_kernel(spec.kernel(), &proof.prefix.spartan)?;
    let resolved = configuration.resolved().ok_or(ProtocolError::UnsupportedLookup)?;
    let geometry = lookup::LookupGeometry::new(spec, lookup_spec, resolved.prover())?;
    geometry.validate(0, commitment)?;
    let (binding, ood) = bind_verifier_statement(
        transcript,
        prefix,
        configuration,
        commitment,
        proof.bitz().ood(),
    )?;
    transcript.absorb_slice(LOOKUP_SESSION);
    transcript.absorb_slice(&resolved.digest());
    let grinding = spec
        .schedule()
        .piop_grinding
        .then(|| piop_wrap_bits(&prefix.security));
    let (verified, lookup) =
        verify_piop_with(transcript, prefix, &binding, proof.prefix(), |t, prime, claim| {
            lookup::verify_phase(
                t,
                spec,
                lookup_spec,
                &geometry,
                &prefix.security,
                grinding,
                lookup_proof,
                prime,
                claim,
            )
        })?;
    let _step5 = tracing::info_span!("step5:open_verify").entered();
    let main_ood = ood
        .opening_claim(
            transcript,
            packed_variables(&prefix.params())?,
            proof.bitz().ood(),
        )
        .map_err(ProtocolError::Bitz)?;
    lookup::verify_opening(
        transcript,
        &geometry,
        resolved,
        &prefix.security,
        &prefix.params(),
        &commitment.root,
        &proof.bitz().transcript,
        main_ood.as_ref(),
        &verified,
        lookup,
        lookup_proof,
    )
}

/// The session tag of the standalone opening's fork.
const STANDALONE_SESSION: &[u8] = b"bitz/bitz-opener/standalone/v1";

impl BitZOpener {
    /// Round 0 at the ladder's own target (`None` for a unique-decoding
    /// ladder), as the crate's standalone opener runs it.
    fn standalone_ood(&self) -> Option<crate::ligerito_flock::OodRoundParams> {
        Some(crate::ligerito_flock::OodRoundParams::at_target(
            self.ood_bits()?,
            self.security.target_security_bits as u32,
            self.security.field == "f256",
            self.deep_round(),
        ))
    }
}

/// The statement of a standalone claim, bound the way the crate's own
/// standalone opener (the `bitz` CLI) binds it: the frame (commitment, the
/// ladder's verifier configuration, the shape, the generator, the prime
/// width, the Round-0 parameters), then the ladder's digest.
fn bind_standalone_statement<T: Transcript>(
    transcript: &mut T,
    opener: &BitZOpener,
    commitment: &Commitment,
    q_bits: usize,
    ood: Option<crate::ligerito_flock::OodRoundParams>,
) {
    crate::ligerito_flock::absorb_standalone_mod_q_statement(
        transcript,
        commitment,
        &opener.layout,
        bitz_generator(),
        q_bits,
        ood,
        opener.pcs.verifier_config(),
    );
    transcript.absorb_slice(STANDALONE_SESSION);
    transcript.absorb_slice(&opener.digest);
}

/// The claim of a standalone opening once its statement and Round 0 are
/// bound: the transcript-sampled prime and point
/// ([`crate::ligerito_flock::sample_standalone_instance`], the CLI's raw
/// claim) as BitZ's factored claim with value `claimed`.
fn standalone_claim<T: Transcript>(
    transcript: &mut T,
    opener: &BitZOpener,
    q_bits: usize,
    claimed: u128,
) -> Result<(BitZParams, LinearClaim), ProtocolError> {
    let instance =
        crate::ligerito_flock::sample_standalone_instance(transcript, &opener.layout, q_bits);
    if claimed >= instance.q {
        return Err(ProtocolError::LigeritoConfig(
            "BitZ claim: value not reduced".into(),
        ));
    }
    crate::ligerito_flock::absorb_standalone_mod_q_claim(transcript, instance.q, claimed);
    let params = opener.params(instance.q)?;
    let claim = LinearClaim::new(
        &params,
        instance.row_weights_q,
        instance.col_weights_q,
        claimed,
    )
    .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
    Ok((params, claim))
}

/// The honest value of the standalone claim on the committed bits of
/// `hint`: the statement, Round 0 and the prime and point draws replayed as
/// [`prove_standalone`] runs them, then the bits folded against the drawn
/// weights. Callers compute it once, outside any timer (the claim is the
/// statement's; the CLI does the same).
pub fn standalone_evaluation(
    opener: &BitZOpener,
    hint: &FlockCommitHint,
) -> Result<u128, ProtocolError> {
    validate_bit_rows(&opener.layout, hint.rows())?;
    let q_bits = crate::ligerito_flock::standalone_q_bits(&opener.layout);
    let ood = opener.standalone_ood();
    let mut transcript = crate::transcript::Blake3Transcript::new();
    bind_standalone_statement(&mut transcript, opener, &hint.commitment, q_bits, ood);
    let _ = crate::ligerito_flock::bind_prover_ood(&mut transcript, hint, ood);
    let instance =
        crate::ligerito_flock::sample_standalone_instance(&mut transcript, &opener.layout, q_bits);
    let params = opener.params(instance.q)?;
    let unresolved =
        LinearClaim::new(&params, instance.row_weights_q, instance.col_weights_q, 0)
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
    let folds =
        crate::bitz::fold::fold_columns(&opener.shape, hint.rows(), unresolved.row_exponents());
    Ok(crate::bitz::fold::reconstruct(
        &unresolved,
        &folds,
        instance.q,
    ))
}

/// Proves a standalone claim `⟨eq(·, r₁) ⊗ eq(·, r₂), f⟩ = claimed` on the
/// committed bits of `hint` — the `bitz` CLI's raw claim (statement frame,
/// Round 0 for a Johnson ladder, transcript-sampled prime and point, claim
/// frame) opened by BitZ's scheme on a transcript forked from that state.
pub fn prove_standalone(
    opener: &BitZOpener,
    hint: &FlockCommitHint,
    claimed: u128,
) -> Result<BitZOpeningProof, ProtocolError> {
    crate::utils::parallel::in_pool(|| prove_standalone_in_pool(opener, hint, claimed))
}

fn prove_standalone_in_pool(
    opener: &BitZOpener,
    hint: &FlockCommitHint,
    claimed: u128,
) -> Result<BitZOpeningProof, ProtocolError> {
    validate_bit_rows(&opener.layout, hint.rows())?;
    let q_bits = crate::ligerito_flock::standalone_q_bits(&opener.layout);
    let ood_params = opener.standalone_ood();
    let mut transcript = crate::transcript::Blake3Transcript::new();
    bind_standalone_statement(
        &mut transcript,
        opener,
        &hint.commitment,
        q_bits,
        ood_params,
    );
    let ood = crate::ligerito_flock::bind_prover_ood(&mut transcript, hint, ood_params)
        .opening_claim(&mut transcript, hint);
    let (params, claim) = standalone_claim(&mut transcript, opener, q_bits, claimed)?;
    let tag = fork_tag(&mut transcript);
    let mut state = build_prover(STANDALONE_SESSION, &tag);
    BitZProver::new(params, WINDOW)
        .prove(
            &claim,
            opener.pcs(),
            hint,
            &mut state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ prove: {error:?}")))?;
    Ok(BitZOpeningProof {
        transcript: state.finish(),
        ood: ood.map(|claim| claim.round),
    })
}

/// Verifies a [`prove_standalone`] proof of `claimed` against `commitment`.
pub fn verify_standalone(
    opener: &BitZOpener,
    commitment: &Commitment,
    claimed: u128,
    proof: &BitZOpeningProof,
) -> Result<(), ProtocolError> {
    crate::utils::parallel::in_pool(|| {
        verify_standalone_in_pool(opener, commitment, claimed, proof)
    })
}

fn verify_standalone_in_pool(
    opener: &BitZOpener,
    commitment: &Commitment,
    claimed: u128,
    proof: &BitZOpeningProof,
) -> Result<(), ProtocolError> {
    validate_commitment(&opener.layout, commitment, opener.pcs.prover_config())?;
    let q_bits = crate::ligerito_flock::standalone_q_bits(&opener.layout);
    let ood_params = opener.standalone_ood();
    let mut transcript = crate::transcript::Blake3Transcript::new();
    bind_standalone_statement(&mut transcript, opener, commitment, q_bits, ood_params);
    let ood = crate::ligerito_flock::bind_verifier_ood(
        &mut transcript,
        opener.packed_vars,
        ood_params,
        proof.ood.as_ref(),
    )
    .map_err(ProtocolError::Bitz)?
    .opening_claim(&mut transcript, opener.packed_vars, proof.ood.as_ref())
    .map_err(ProtocolError::Bitz)?;
    let (params, claim) = standalone_claim(&mut transcript, opener, q_bits, claimed)?;
    let tag = fork_tag(&mut transcript);
    BitZVerifier::new(params, WINDOW)
        .verify(
            &claim,
            opener.pcs(),
            Root(commitment.root),
            build_verifier(STANDALONE_SESSION, &tag, &proof.transcript),
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ verify: {error:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        piop::spartan::{
            Lambda100,
            mul::{MulLayout, MulWitness},
        },
        transcript::Blake3Transcript,
    };

    fn u32_witness(multiplications: usize) -> MulWitness<u32> {
        let inputs: Vec<(u32, u32)> = (0..multiplications as u64)
            .map(|i| {
                let a = (i.wrapping_mul(0x9e37_79b9) ^ 0x5bd1_e995) as u32;
                let b = (i.wrapping_mul(0x85eb_ca6b) ^ 0xc2b2_ae35) as u32;
                (a, b)
            })
            .collect();
        MulWitness::<u32>::from_inputs(&inputs).unwrap()
    }

    fn u64_witness(multiplications: usize) -> MulWitness<u64> {
        let mut state = 0x243f_6a88_85a3_08d3_u64;
        MulWitness::<u64>::from_fn(multiplications, |_| {
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            (next(), next())
        })
        .unwrap()
    }

    /// The u32 relation proves and verifies through the BitZ opener under
    /// both ladders; a flipped opening byte and a foreign proof are
    /// rejected.
    #[test]
    fn u32_products_prove_through_bitz_under_both_ladders() {
        let multiplications = 1 << 15;
        let witness = u32_witness(multiplications);
        let layout = MulLayout::<u32>::new(multiplications).unwrap();
        for ladder in [
            BitZLigerito::Fast,
            BitZLigerito::Selected(LigeritoSelection::MATCHED_UDR),
        ] {
            let (prefix, opener) =
                BitZOpener::prepare::<Lambda100, _>(layout, ladder, 100).unwrap();
            // Round 0 runs for the Johnson ladder only.
            assert_eq!(
                prefix.security().ood.is_some(),
                matches!(ladder, BitZLigerito::Fast),
                "{ladder:?}"
            );
            let hint = opener.commit(witness.bitz_bit_rows()).unwrap();
            let proof = prove(
                &mut Blake3Transcript::new(),
                &prefix,
                &opener,
                &witness,
                &hint,
            )
            .unwrap();
            verify(
                &mut Blake3Transcript::new(),
                &prefix,
                &opener,
                &hint.commitment,
                &proof,
            )
            .unwrap();
            assert_eq!(proof.bitz().ood.is_some(), prefix.security().ood.is_some());
            let bytes = proof.bitz().to_bytes();
            assert_eq!(
                BitZOpeningProof::from_bytes(&bytes).as_ref(),
                Some(proof.bitz())
            );
            let (bits, term) = opener.opening_bits(prefix.security().ood);
            assert!(bits >= 100.0, "{ladder:?}: {bits} bits ({term})");
            if proof.bitz().ood.is_some() {
                // A wrong out-of-domain value is caught by the batched opening.
                let mut tampered = proof.clone();
                let round = tampered.bitz_mut().ood.as_mut().unwrap();
                round.y = round.y + field::Gf128::ONE;
                assert!(
                    verify(
                        &mut Blake3Transcript::new(),
                        &prefix,
                        &opener,
                        &hint.commitment,
                        &tampered
                    )
                    .is_err()
                );
            }

            let mut tampered = proof.clone();
            tampered.bitz_mut().transcript.narg_string[7] ^= 1;
            assert!(
                verify(
                    &mut Blake3Transcript::new(),
                    &prefix,
                    &opener,
                    &hint.commitment,
                    &tampered
                )
                .is_err()
            );
            let mut tampered = proof.clone();
            let last = tampered.bitz().transcript.hints.len() - 1;
            tampered.bitz_mut().transcript.hints[last] ^= 1;
            assert!(
                verify(
                    &mut Blake3Transcript::new(),
                    &prefix,
                    &opener,
                    &hint.commitment,
                    &tampered
                )
                .is_err()
            );
        }
    }

    #[test]
    fn dirty_workspace_preserves_opening_bytes() {
        use crate::bitz::workspace::Workspace;

        assert!(Workspace::for_log_bits(31).is_none());
        assert!(Workspace::for_log_bits(33).is_none());
        let workspace = Workspace::for_log_bits(32).unwrap();
        // Exercise the same reuse path on a small grid so the test needs only a few MiB.
        let shape = Shape::reference(22).unwrap();
        let mut opener = BitZOpener::new(
            shape.layout(),
            BitZLigerito::parse("custom:3:4", 100).unwrap(),
            100,
        )
        .unwrap();
        let rows = |word| vec![vec![word; shape.rows() / 64]; shape.columns()];
        let open = |opener: &BitZOpener, hint: &FlockCommitHint| {
            let value = standalone_evaluation(opener, hint).unwrap();
            let bytes = prove_standalone(opener, hint, value).unwrap().to_bytes();
            let decoded = BitZOpeningProof::from_bytes(&bytes).unwrap();
            verify_standalone(opener, &hint.commitment, value, &decoded).unwrap();
            bytes
        };

        assert!(opener.pcs.workspace.is_none());
        let expected = open(&opener, &opener.commit(rows(0)).unwrap());
        opener.pcs.workspace = Some(workspace.clone());
        let first = opener.commit(rows(u64::MAX)).unwrap();
        open(&opener, &first);
        let column = first.packed_cols()[0].as_ptr();
        let groups = shape.columns().div_ceil(64);
        assert!(workspace.take_columns(groups).is_empty());
        drop(first);

        let columns = workspace.take_columns(groups);
        assert_eq!(columns.len(), groups);
        assert!(columns.iter().all(Vec::is_empty));
        workspace.return_columns(columns);
        let mut arena = workspace.take_arena();
        assert!(arena.is_empty());
        assert_eq!(arena.capacity(), 1 << (shape.log_bits() - 4));
        arena.resize(arena.capacity(), field::Gf128::ONE);
        let storage = arena.as_ptr();
        workspace.return_arena(arena);

        let next = opener.commit(rows(0)).unwrap();
        assert_eq!(open(&opener, &next), expected);
        assert_eq!(next.packed_cols()[0].as_ptr(), column);
        let returned = workspace.take_arena();
        assert_eq!(returned.as_ptr(), storage);
        drop(opener);
        assert_eq!(std::sync::Arc::strong_count(&workspace), 1);
    }

    /// The standalone claim (the CLI's raw claim through BitZ's scheme):
    /// Round 0 runs for a Johnson ladder and is absent for a unique-decoding
    /// one; the honest value verifies, and a different value, a changed
    /// Round-0 value, a stray Round-0 record and a flipped byte do not.
    #[test]
    fn standalone_claim_binds_its_value_and_round_0() {
        let shape = Shape::reference(22).unwrap();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let rows: Vec<Vec<u64>> = (0..shape.columns())
            .map(|_| (0..shape.rows() / 64).map(|_| next()).collect())
            .collect();
        for ladder in ["custom:1:4", "udr:1:4", "beep:1:4", "beep-prs:1:4"] {
            let opener = BitZOpener::new(
                shape.layout(),
                BitZLigerito::parse(ladder, 100).unwrap(),
                100,
            )
            .unwrap();
            let hint = opener.commit(rows.clone()).unwrap();
            let claimed = standalone_evaluation(&opener, &hint).unwrap();
            let proof = prove_standalone(&opener, &hint, claimed).unwrap();
            assert_eq!(proof.ood.is_some(), opener.ood_bits().is_some(), "{ladder}");
            verify_standalone(&opener, &hint.commitment, claimed, &proof).unwrap();
            let bytes = proof.to_bytes();
            assert_eq!(
                BitZOpeningProof::from_bytes(&bytes).as_ref(),
                Some(&proof)
            );
            assert!(
                verify_standalone(&opener, &hint.commitment, claimed ^ 1, &proof).is_err(),
                "{ladder}: a different value"
            );
            let mut tampered = proof.clone();
            match tampered.ood.as_mut() {
                // A BEEP ladder's round: one of its DEEP answers.
                Some(round) if !round.deep.is_empty() => round.deep[0] += field::Gf128::ONE,
                Some(round) => round.y = round.y + field::Gf128::ONE,
                None => {
                    tampered.ood = Some(OodRound {
                        y: field::Gf128::ONE,
                        y_ext: None,
                        nonce: None,
                        deep: Vec::new(),
                    })
                }
            }
            assert!(
                verify_standalone(&opener, &hint.commitment, claimed, &tampered).is_err(),
                "{ladder}: Round 0"
            );
            let mut tampered = proof.clone();
            tampered.transcript.narg_string[9] ^= 1;
            assert!(
                verify_standalone(&opener, &hint.commitment, claimed, &tampered).is_err(),
                "{ladder}: a flipped byte"
            );
        }
    }

    /// Same committed bits, lane counts, rate and residual size in each
    /// pair. The transcript derives the claim separately for each root.
    #[test]
    fn beep_prs_standalone_roundtrip_and_profile_separation() {
        let shape = Shape::reference(22).unwrap();
        let mut seed = 0xa173_36e9_0b42_6711u64;
        let rows: Vec<Vec<u64>> = (0..shape.columns())
            .map(|_| {
                (0..shape.rows() / 64)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        seed
                    })
                    .collect()
            })
            .collect();
        for (rate, target) in [(1, 100), (3, 100), (1, 128)] {
            let open = |family| {
                let profile = format!("{family}:{rate}:4");
                let ladder = BitZLigerito::parse(&profile, target).unwrap();
                BitZOpener::new(shape.layout(), ladder, target).unwrap()
            };
            let rs = open("beep");
            let prs = open("beep-prs");
            let mut roots = Vec::new();
            for (name, opener, other) in [("beep", &rs, &prs), ("beep-prs", &prs, &rs)] {
                let hint = opener.commit(rows.clone()).unwrap();
                roots.push(hint.commitment.root);
                let claim = standalone_evaluation(opener, &hint).unwrap();
                let proof = prove_standalone(opener, &hint, claim).unwrap();
                let bytes = proof.to_bytes();
                let decoded = BitZOpeningProof::from_bytes(&bytes).unwrap();
                verify_standalone(opener, &hint.commitment, claim, &decoded).unwrap();
                assert!(verify_standalone(other, &hint.commitment, claim, &decoded).is_err());
                let other_claim = standalone_evaluation(other, &hint).unwrap();
                assert!(prove_standalone(other, &hint, other_claim).is_err());
                println!(
                    "{name}:{rate}:4 target={target} queries={:?} opening_bytes={}",
                    opener.pcs.verifier_config().queries,
                    bytes.len(),
                );
            }
            assert_ne!(roots[0], roots[1]);
        }
    }

    /// A BEEP opening (`beep:1:4`): its Round 0 is level 0's DEEP samples
    /// (the answers to the points the first fold uses, no proof of work at
    /// the ladder's target, no out-of-domain point), it reaches its target,
    /// and it rejects a changed answer, a round of another form and a
    /// changed DEEP value of the opening, which the transcript holds and
    /// the hint does not repeat.
    #[test]
    fn beep_opening_runs_deep_round_0_and_rejects_changes() {
        use flock_core::pcs::ligerito::beep;
        for log_bits in [20usize, 22, 25] {
            let shape = Shape::reference(log_bits).unwrap();
            let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ log_bits as u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let rows: Vec<Vec<u64>> = (0..shape.columns())
                .map(|_| (0..shape.rows() / 64).map(|_| next()).collect())
                .collect();
            let opener = BitZOpener::new(
                shape.layout(),
                BitZLigerito::parse("beep:1:4", 100).unwrap(),
                100,
            )
            .unwrap();
            // The round: level 0's points, no grinding at the ladder's
            // target, its bits those of level 0's sampling round.
            let config = opener.pcs.verifier_config();
            let (drawn, answered) = beep::level0_points(config).unwrap();
            let round = opener.deep_round().expect("a BEEP ladder's round");
            assert_eq!(
                (round.points as usize, round.answered as usize),
                (drawn, answered)
            );
            assert_eq!(round.folds as usize, config.initial_k);
            let params = opener.standalone_ood().expect("a BEEP ladder runs Round 0");
            assert_eq!((params.grinding_bits, params.deep), (0, Some(round)));
            let level0 = &opener.security.levels[0];
            assert_eq!(opener.ood_bits(), level0.paper_predicted_ood_bits());
            assert!(opener.ood_bits().unwrap() >= 100.0);
            let (bits, term) = opener.opening_bits(Some(params));
            assert!(bits >= 100.0, "2^{log_bits}: {bits} bits ({term})");
            // A round at a target above its bits is topped up by grinding.
            let above = crate::ligerito_flock::ood_round_params(
                opener.security(),
                opener.packed_vars,
                opener.ood_bits().unwrap().ceil() as u32 + 3,
            )
            .unwrap();
            assert!((3..=4).contains(&above.grinding_bits) && above.deep == Some(round));

            let hint = opener.commit(rows).unwrap();
            let claimed = standalone_evaluation(&opener, &hint).unwrap();
            let proof = prove_standalone(&opener, &hint, claimed).unwrap();
            verify_standalone(&opener, &hint.commitment, claimed, &proof).unwrap();
            let record = proof.ood.as_ref().expect("the round's messages");
            assert_eq!(record.deep.len(), answered);
            assert!(record.nonce.is_none() && record.y_ext.is_none());
            assert_eq!(record.y, field::Gf128::ZERO);
            assert_eq!(record.payload_bytes(), 16 * answered);
            let decoded = BitZOpeningProof::from_bytes(&proof.to_bytes()).unwrap();
            assert_eq!(decoded, proof);
            verify_standalone(&opener, &hint.commitment, claimed, &decoded).unwrap();

            // The round's messages.
            let rejects = |what: &str, edit: &dyn Fn(&mut OodRound)| {
                let mut tampered = proof.clone();
                edit(tampered.ood.as_mut().unwrap());
                assert!(
                    verify_standalone(&opener, &hint.commitment, claimed, &tampered).is_err(),
                    "2^{log_bits}: {what}"
                );
            };
            for i in 0..answered {
                rejects("a changed answer", &|round| {
                    round.deep[i] += field::Gf128::ONE
                });
            }
            rejects("an answer less", &|round| round.deep.truncate(answered - 1));
            rejects("an answer more", &|round| {
                round.deep.push(field::Gf128::ZERO)
            });
            rejects("a nonce that is not due", &|round| round.nonce = Some(0));
            rejects("an out-of-domain value", &|round| {
                round.y = field::Gf128::ONE
            });
            rejects("a round over the extension", &|round| {
                round.y_ext = Some(field::Gf128::ZERO);
            });
            rejects("an out-of-domain point's round", &|round| {
                *round = OodRound {
                    y: round.deep[0],
                    y_ext: None,
                    nonce: None,
                    deep: Vec::new(),
                };
            });
            let mut none = proof.clone();
            none.ood = None;
            assert!(verify_standalone(&opener, &hint.commitment, claimed, &none).is_err());

            // The opening's DEEP values: level 0's answers are the round's,
            // and the others are in the transcript alone. The Ligerito proof
            // (the last hint) holds none: its bincode encoding ends with
            // their count, zero, and the fold nonces (a `u64` count, 8
            // bytes each).
            let deep = beep::deep_value_count(config, true).unwrap();
            assert_eq!(
                deep + answered,
                beep::deep_value_count(config, false).unwrap()
            );
            let nonces = beep::fold_nonce_count(config).unwrap();
            let hints = &proof.transcript.hints;
            let end = hints.len() - 8 - 8 * nonces;
            assert_eq!(hints[end - 8..end], 0u64.to_le_bytes());
            assert_eq!(hints[end..end + 8], (nonces as u64).to_le_bytes());
            // In the transcript the last fold's last slope precedes that
            // fold's nonce (when the level grinds), the next sumcheck
            // message, the final message and the last query nonce.
            let narg = &proof.transcript.narg_string;
            let last = opener.security.levels.last().unwrap();
            let tail = 8
                + 16 * (1usize << opener.security.final_block.yr_log_n)
                + 32
                + 8 * usize::from(last.fold_grinding_bits > 0);
            for (what, at) in [
                ("the last slope", narg.len() - tail - 1),
                ("the last slope's first byte", narg.len() - tail - 16),
                ("a slope before it", narg.len() - tail - 17),
                ("the final message", narg.len() - 9),
            ] {
                let mut tampered = proof.clone();
                tampered.transcript.narg_string[at] ^= 1;
                assert!(
                    verify_standalone(&opener, &hint.commitment, claimed, &tampered).is_err(),
                    "2^{log_bits}: {what}"
                );
            }
            // A proof cut short in either stream is refused.
            for cut_narg in [true, false] {
                let mut cut = proof.clone();
                if cut_narg {
                    cut.transcript.narg_string.truncate(narg.len() - 16);
                } else {
                    cut.transcript.hints.truncate(hints.len() - 8);
                }
                assert!(verify_standalone(&opener, &hint.commitment, claimed, &cut).is_err());
            }
        }
    }

    /// A BEEP opening at 128 bits (2^22 and 2^24 committed bits): its Round
    /// 0 takes no proof of work, and the proof verifies. Prints the ladder's
    /// grinding and the time of a proof.
    /// `cargo test --release --lib beep_opening_at_128_bits -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn beep_opening_at_128_bits() {
        for log_bits in [22usize, 24] {
            let shape = Shape::reference(log_bits).unwrap();
            let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ log_bits as u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let rows: Vec<Vec<u64>> = (0..shape.columns())
                .map(|_| (0..shape.rows() / 64).map(|_| next()).collect())
                .collect();
            let opener = BitZOpener::new(
                shape.layout(),
                BitZLigerito::parse("beep:1:4", 128).unwrap(),
                128,
            )
            .unwrap();
            let params = opener.standalone_ood().expect("a BEEP ladder runs Round 0");
            assert_eq!(params.grinding_bits, 0);
            let levels: Vec<String> = opener
                .security
                .levels
                .iter()
                .map(|l| {
                    format!(
                        "{:?} fold grind {} query grind {} Q {}",
                        l.deep_points, l.fold_grinding_bits, l.grinding_bits, l.queries
                    )
                })
                .collect();
            println!(
                "2^{log_bits}: round 0 {:.1} bits + {} grinding, levels: {}",
                opener.ood_bits().unwrap(),
                params.grinding_bits,
                levels.join(" | ")
            );
            let hint = opener.commit(rows).unwrap();
            let claimed = standalone_evaluation(&opener, &hint).unwrap();
            let mut times = Vec::new();
            for _ in 0..3 {
                let started = std::time::Instant::now();
                let proof = prove_standalone(&opener, &hint, claimed).unwrap();
                times.push(started.elapsed().as_secs_f64() * 1e3);
                verify_standalone(&opener, &hint.commitment, claimed, &proof).unwrap();
                assert!(proof.ood.as_ref().unwrap().nonce.is_none());
            }
            println!("2^{log_bits}: prove {times:.1?} ms");
        }
    }

    /// A proof under one ladder does not verify under the other (the
    /// statement binding covers the ladder).
    #[test]
    fn ladders_are_bound() {
        let multiplications = 1 << 15;
        let witness = u64_witness(multiplications);
        let layout = MulLayout::<u64>::new(multiplications).unwrap();
        let (prefix, fast) =
            BitZOpener::prepare::<Lambda100, _>(layout, BitZLigerito::Fast, 100).unwrap();
        let (udr_prefix, udr) = BitZOpener::prepare::<Lambda100, _>(
            layout,
            BitZLigerito::Selected(LigeritoSelection::MATCHED_UDR),
            100,
        )
        .unwrap();
        let hint = fast.commit(witness.bitz_bit_rows()).unwrap();
        let proof = prove(
            &mut Blake3Transcript::new(),
            &prefix,
            &fast,
            &witness,
            &hint,
        )
        .unwrap();
        verify(
            &mut Blake3Transcript::new(),
            &prefix,
            &fast,
            &hint.commitment,
            &proof,
        )
        .unwrap();
        assert!(
            verify(
                &mut Blake3Transcript::new(),
                &udr_prefix,
                &udr,
                &hint.commitment,
                &proof
            )
            .is_err()
        );
    }

    /// Under a resolved ladder the statement phase is the crate's own
    /// runner's ([`PreparedRelation::with_ligerito`]): the configuration
    /// the statement binds is the one the scheme runs, the commitment is
    /// the runner's, and the statement, the policy digest and Round 0 are
    /// absorbed in the runner's order, so the Round-0 record of a proof is
    /// the forest proof's.
    #[test]
    fn statement_phase_matches_the_runner() {
        use crate::piop::spartan::{mul::MulWord, protocol as runner};

        fn check<T: MulWord>(input: impl FnMut(usize) -> (T, T))
        where
            MulLayout<T>: RelationSpec<Witness = MulWitness<T>>,
        {
            let layout = MulLayout::<T>::new(1 << 15)
                .unwrap()
                .with_split_shift(0)
                .unwrap();
            let witness = MulWitness::from_fn_with_layout(layout, input).unwrap();
            let selection = LigeritoSelection::JOHNSON;
            let forest =
                PreparedRelation::new_with_profile_and_ligerito::<Lambda100>(layout, selection)
                    .unwrap();
            let (prefix, opener) = BitZOpener::prepare::<Lambda100, _>(
                layout,
                BitZLigerito::Selected(selection),
                100,
            )
            .unwrap();
            let configuration = opener.opener();
            let resolved = configuration.resolved().expect("a resolved ladder");
            assert_eq!(resolved.digest(), forest.ligerito_configuration().digest());
            assert_eq!(resolved.digest(), opener.digest());
            // What the statement binds and the commitment is checked against
            // is what BitZ commits and opens under.
            let bound = configuration.binding_config().unwrap();
            assert_eq!(
                format!("{bound:?}"),
                format!("{:?}", opener.pcs().prover_config())
            );
            assert_eq!(
                format!("{:?}", configuration.verifier().unwrap()),
                format!("{:?}", opener.pcs().verifier_config())
            );
            assert_eq!(prefix.security().ood, forest.security().ood);
            assert!(prefix.security().ood.is_some());

            let rows = witness.bitz_bit_rows();
            let forest_hint = runner::commit(&forest, rows.clone()).unwrap();
            let hint = opener.commit(rows).unwrap();
            assert_eq!(hint.commitment.root, forest_hint.commitment.root);
            let forest_proof = runner::prove(
                &mut Blake3Transcript::new(),
                &forest,
                &witness,
                &forest_hint,
            )
            .unwrap();
            let proof = prove(
                &mut Blake3Transcript::new(),
                &prefix,
                &opener,
                &witness,
                &hint,
            )
            .unwrap();
            verify(
                &mut Blake3Transcript::new(),
                &prefix,
                &opener,
                &hint.commitment,
                &proof,
            )
            .unwrap();
            assert!(proof.bitz().ood().is_some());
            assert_eq!(proof.bitz().ood(), forest_proof.bitz().ood());
        }

        check::<u32>(|i| {
            let i = i as u32;
            (
                i.wrapping_mul(0x9e37_79b9) ^ 0x5bd1_e995,
                i.wrapping_mul(0x85eb_ca6b) ^ 0xc2b2_ae35,
            )
        });
        check::<u64>(|i| {
            let i = i as u64;
            (
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x243f_6a88_85a3_08d3,
                !i.rotate_left(17),
            )
        });
    }

    /// The commitment is checked against the opener's configuration up
    /// front on both sides, as the crate's own runner does: a commitment
    /// that declares another rate, profile or size is refused as such, not
    /// later by a transcript mismatch.
    #[test]
    fn commitment_configuration_is_checked_up_front() {
        let multiplications = 1 << 15;
        let witness = u32_witness(multiplications);
        let layout = MulLayout::<u32>::new(multiplications).unwrap();
        // Rate 1/8, the ladder of the paper's u32 rows.
        let ladder = BitZLigerito::parse("custom:3:4", 100).unwrap();
        let (prefix, opener) = BitZOpener::prepare::<Lambda100, _>(layout, ladder, 100).unwrap();
        let mut hint = opener.commit(witness.bitz_bit_rows()).unwrap();
        let proof = prove(
            &mut Blake3Transcript::new(),
            &prefix,
            &opener,
            &witness,
            &hint,
        )
        .unwrap();
        verify(
            &mut Blake3Transcript::new(),
            &prefix,
            &opener,
            &hint.commitment,
            &proof,
        )
        .unwrap();
        let changes: [fn(&mut flock_core::pcs::commit::PcsParams); 3] = [
            |params| params.log_inv_rate += 1,
            |params| params.profile = LigeritoProfile::Slim,
            |params| params.m += 1,
        ];
        for change in changes {
            let mut foreign = hint.commitment.clone();
            change(&mut foreign.params);
            assert!(matches!(
                verify(
                    &mut Blake3Transcript::new(),
                    &prefix,
                    &opener,
                    &foreign,
                    &proof
                ),
                Err(ProtocolError::CommitmentConfigMismatch)
            ));
        }
        hint.commitment.params.log_inv_rate += 1;
        assert!(matches!(
            prove(
                &mut Blake3Transcript::new(),
                &prefix,
                &opener,
                &witness,
                &hint
            ),
            Err(ProtocolError::CommitmentConfigMismatch)
        ));
    }

    /// A prefix that credits forest or ring-switch grinding (λ = 128 built
    /// without [`BitZOpener::prepare`]) is refused by the direct discharge
    /// before any transcript work, as the reduced discharge refuses it.
    #[test]
    fn a_prefix_crediting_opener_grinding_is_not_discharged() {
        let multiplications = 1 << 15;
        let witness = u32_witness(multiplications);
        let layout = MulLayout::<u32>::new(multiplications).unwrap();
        let (prefix, opener) =
            BitZOpener::prepare::<Lambda100, _>(layout, BitZLigerito::Fast, 100).unwrap();
        let hint = opener.commit(witness.bitz_bit_rows()).unwrap();
        let proof = prove(
            &mut Blake3Transcript::new(),
            &prefix,
            &opener,
            &witness,
            &hint,
        )
        .unwrap();
        let credited =
            PreparedRelationPrefix::new::<crate::piop::spartan::Lambda128>(layout).unwrap();
        let security = credited.security();
        assert!(
            security.forest_round_grinding_bits != 0 || security.ring_switch_grinding_bits != 0
        );
        let ladder = BitZLigerito::Selected(LigeritoSelection::ValidatedUdr);
        let udr = BitZOpener::new(RelationSpec::committed_layout(&layout), ladder, 128).unwrap();
        let mut transcript = Blake3Transcript::new();
        let fresh = transcript.state_digest();
        assert!(matches!(
            prove(&mut transcript, &credited, &udr, &witness, &hint),
            Err(ProtocolError::UnsupportedProfile)
        ));
        assert!(matches!(
            verify(&mut transcript, &credited, &udr, &hint.commitment, &proof),
            Err(ProtocolError::UnsupportedProfile)
        ));
        assert_eq!(transcript.state_digest(), fresh);
    }

    /// A stated length past the end of the input is a truncation, not an
    /// overflow. (Under overflow checks, as in a debug build, the unchecked
    /// `at + len` panicked; in release it wrapped to an empty range, so only
    /// a debug run tells the two apart.)
    #[test]
    fn opening_codec_rejects_an_oversized_length() {
        for len in [u64::MAX, u64::MAX - 7, 1 << 40] {
            let mut bytes = len.to_le_bytes().to_vec();
            bytes.extend_from_slice(&[0; 16]);
            assert_eq!(BitZOpeningProof::from_bytes(&bytes), None, "{len}");
            let mut bytes = 0u64.to_le_bytes().to_vec();
            bytes.extend_from_slice(&len.to_le_bytes());
            assert_eq!(BitZOpeningProof::from_bytes(&bytes), None, "{len}");
        }
    }

    /// Round 0 is reported with the grinding the proof runs (the profile's
    /// λ, as `prepare` adopts it), not at the ladder's own target.
    #[test]
    fn round_0_is_reported_as_it_runs() {
        let layout = MulLayout::<u32>::new(1 << 15).unwrap();
        // A Johnson ladder resolved above the profile's λ = 100.
        let ladder = BitZLigerito::parse("custom:1:4", 110).unwrap();
        let (prefix, opener) = BitZOpener::prepare::<Lambda100, _>(layout, ladder, 110).unwrap();
        let bits = opener.ood_bits().unwrap();
        let executed = prefix.security().ood.unwrap();
        assert_eq!(
            executed.grinding_bits,
            (100.0 - bits).max(0.0).ceil() as u32
        );
        let booked = prefix
            .security()
            .accounting
            .terms
            .iter()
            .find(|term| term.name == "step0:ood-draw")
            .unwrap();
        assert_eq!(opener.round_0_bits(Some(executed)), Some(booked.bits));
        assert_eq!(opener.round_0_bits(None), None);
        // The ladder's own target would grind more than runs.
        let at_target =
            crate::ligerito_flock::ood_round_params(opener.security(), opener.packed_vars, 110)
                .unwrap();
        assert!(at_target.grinding_bits > executed.grinding_bits, "{bits}");
        let (reported, term) = opener.opening_bits(Some(executed));
        assert!(reported <= booked.bits, "{reported} ({term})");
        assert!(
            reported < bits + f64::from(at_target.grinding_bits),
            "{reported} ({term})"
        );
        // A Johnson ladder without its Round 0 is credited nothing.
        assert_eq!(opener.opening_bits(None).0, 0.0);
    }

    /// Native terms come from the executed schedule; the independent Flock
    /// field floor remains visible even when controllable terms reach 128 bits.
    #[test]
    fn prepare_accounts_for_the_executed_native_schedule() {
        let layout = MulLayout::<u32>::new(1 << 15).unwrap();
        let ladder = BitZLigerito::Selected(LigeritoSelection::ValidatedUdr);
        let (low, _) = BitZOpener::prepare::<Lambda100, _>(layout, ladder, 100).unwrap();
        assert_eq!(low.security().native_grinding_nonce_count(), 0);
        assert!(low.security().accounting.controllable_bits() >= 100.0);
        let (high, opener) =
            BitZOpener::prepare::<crate::piop::spartan::Lambda128, _>(layout, ladder, 128)
                .unwrap();
        assert!(high.security().native_grinding_nonce_count() > 0);
        assert!(high.security().accounting.controllable_bits() >= 128.0);
        assert!((high.security().accounting.achieved_bits() - (128.0 - 3f64.log2())).abs() < 1e-9);
        let witness = u32_witness(1 << 15);
        let hint = opener.commit(witness.bitz_bit_rows()).unwrap();
        let proof = prove(
            &mut Blake3Transcript::new(),
            &high,
            &opener,
            &witness,
            &hint,
        )
        .unwrap();
        verify(
            &mut Blake3Transcript::new(),
            &high,
            &opener,
            &hint.commitment,
            &proof,
        )
        .unwrap();
    }
}

/// The session tag of the reduced (two-prime, virtual) discharge's fork.
const REDUCED_SESSION: &[u8] = b"bitz/bitz-opener/reduced/v1";

/// The session tag of the reduced discharge through the DIRECT opening (a
/// relation without a virtual map), for the statement and the fork.
const REDUCED_DIRECT_SESSION: &[u8] = b"bitz/bitz-opener/reduced-direct/v1";

/// Binds the direct reduced session and the ladder's identity right after
/// the statement, as [`prove_direct`] binds its own session.
fn bind_reduced_direct_session<T: Transcript>(transcript: &mut T, opener: &Opener) {
    transcript.absorb_slice(REDUCED_DIRECT_SESSION);
    transcript.absorb_slice(&opener.resolved().map_or([0; 32], ResolvedLigerito::digest));
}

/// The scheme over the relation's opener: a resolved ladder's security
/// config, or explicit configurations (MultiSwap's UDR ladder).
fn reduced_pcs(opener: &Opener, committed: &Shape) -> Result<BitzPcs, ProtocolError> {
    let pcs = match opener {
        Opener::Resolved(resolved) => {
            BitzPcs::with_security(committed, resolved.security(), LigeritoProfile::Fast)
        }
        Opener::Custom {
            prover: Some(prover),
            verifier: Some(verifier),
        } => BitzPcs::from_configs(committed, prover.clone(), verifier.clone()),
        Opener::Custom { .. } => return Err(ProtocolError::OpenerConfigUnavailable),
    };
    pcs.map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ pcs: {error:?}")))
}

/// The derived grid `h = M·f` the claim is about, as per-column bit rows of
/// the opening layout: the relation's own derived rows when it materialises
/// them, the committed rows under an identity map between equal grids (the
/// statement's direct case), and otherwise the map applied to the committed
/// rows (every source cell XORed into the derived cells it feeds; `O(nnz)`).
fn derived_bit_rows<S: RelationSpec>(
    spec: &S,
    witness: &S::Witness,
    committed: &IntegerMatrixLayout,
    opening: &IntegerMatrixLayout,
    rows: &[Vec<u64>],
) -> Vec<Vec<u64>> {
    if let Some(derived) = spec.derived_rows(witness) {
        return derived;
    }
    let map = match spec.map() {
        Some(map) if !(map.is_identity() && opening == committed) => map,
        _ => return rows.to_vec(),
    };
    use circuit::linear_map::binary::VirtualMap;
    let words = opening.rows() / 64;
    let mut derived = vec![vec![0u64; words]; opening.cols()];
    let t_f = committed.row_vars;
    let t_h = opening.row_vars;
    for (source_column, row) in rows.iter().enumerate() {
        for (word_index, &word) in row.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let b = word_index * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let source = (source_column << t_f) | b;
                if let Some(targets) = map.column_rows(source) {
                    for d in targets {
                        let (c, r) = (d >> t_h, d & ((1 << t_h) - 1));
                        derived[c][r / 64] ^= 1u64 << (r % 64);
                    }
                }
            }
        }
    }
    derived
}

/// Proves a two-prime relation (Strategy 2): the protocol prefix over the
/// fingerprint prime, the integer lift `mu'` and the grinded draw of the
/// reduction prime, then the reduced claim. A relation with a virtual map
/// (MultiSwap) discharges it through the scheme's virtual opening
/// ([`crate::bitz::virt`]): the fold and GKR run over the derived grid on a
/// forked transcript and the transposed claim is opened on the commitment
/// under the relation's own ladder. A relation without one (the u32
/// multiplications) opens the reduced claim on the committed grid, as
/// [`prove_direct`] opens its one-prime claim.
pub fn prove_reduced<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prepared: &PreparedRelation<S>,
    witness: &S::Witness,
    hint: &FlockCommitHint,
) -> Result<Proof, ProtocolError> {
    let prefix = &prepared.prefix;
    let opener = &prepared.opener;
    let spec = &prefix.spec;
    spec.check_witness(witness)?;
    let p = prepared.params();
    let pc = opener.prover()?;
    validate_bit_rows(&p, hint.rows())?;
    validate_commitment(&p, &hint.commitment, pc)?;
    let security = &prefix.security;
    let reduction = security
        .reduction
        .ok_or(ProtocolError::UnsupportedProfile)?;
    let domains = spec.domains();
    let map = spec.map();
    let (binding, ood) = bind_prover_statement(transcript, prefix, opener, hint)?;
    if map.is_none() {
        bind_reduced_direct_session(transcript, opener);
    }
    let proved = prove_piop(transcript, prefix, witness, &binding)?;
    let prime = &proved.prime;
    let row_weights = bitify::dense_row_weights(&proved.opening, &proved.table, prime)?;
    let col_weights: Vec<u128> = bitify::column_weights(&proved.opening, prime)?;
    let step5_0_scope = tracing::info_span!("step5_0:reduce_prove").entered();
    let mu_prime = step50_integer_lift(hint.rows(), &row_weights, &col_weights);
    if !step50_accepts_lift(
        &mu_prime,
        proved.opening.claimed,
        prime.modulus_u128(),
        p.cells(),
    ) {
        return Err(ProtocolError::InvalidIntegerLift);
    }
    bind_claim_frame(
        transcript,
        spec,
        ClaimFrame {
            field: prime,
            binding: &binding,
            matrices_digest: &proved.matrices_digest,
            terminal_claim: &proved.terminal_claim,
            opening: &proved.opening,
            row_weights: &row_weights,
            col_weights: &col_weights,
            mu_prime: Some(&mu_prime),
        },
    )?;
    let nonce = grind_and_absorb_in_domain(
        transcript,
        domains.reduction_grinding,
        0,
        reduction.grinding,
    )?;
    let reduced = sample_mod_q(
        transcript,
        domains.reduction_prime,
        reduction.min,
        reduction.max,
    )?;
    let (rows_reduced, cols_reduced, claimed_reduced) = step50_reduce(
        &row_weights,
        &col_weights,
        &mu_prime,
        reduced.modulus_u128(),
    );
    drop(step5_0_scope);

    let _step5 = tracing::info_span!("step5:open_prove").entered();
    let Some(map) = map else {
        let pcs = pcs_from_config(&opening_shape(&p)?, pc)?
            .with_native_policy(security.native_policy()?);
        let params = opening_params(&p, reduced.modulus_u128())?;
        let claim = LinearClaim::new(&params, rows_reduced, cols_reduced, claimed_reduced)
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
        let ood = ood.opening_claim(transcript, hint);
        let tag = fork_tag(transcript);
        let mut state = build_prover(REDUCED_DIRECT_SESSION, &tag);
        state.public_message(&proved.bridge_digest);
        BitZProver::new(params, WINDOW)
            .prove(
                &claim,
                &pcs,
                hint,
                &mut state,
                ood.as_ref().map(|claim| claim.as_claim()),
            )
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ prove: {error:?}")))?;
        return Ok(Proof::from_parts(
            proved.messages,
            Some(ReductionProof { mu_prime, nonce }),
            BitZOpeningProof {
                transcript: state.finish(),
                ood: ood.map(|claim| claim.round),
            },
        ));
    };
    let opening_layout = spec.opening_layout();
    let derived_shape = Shape::new(opening_layout.row_vars, opening_layout.col_vars)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ derived shape: {error:?}")))?;
    let committed = Shape::new(p.row_vars, p.col_vars)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ shape: {error:?}")))?;
    let params = BitZParams::new(
        derived_shape,
        reduced.modulus_u128(),
        bitz_generator().into(),
    )
    .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ params: {error:?}")))?;
    let claim = LinearClaim::new(&params, rows_reduced, cols_reduced, claimed_reduced)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
    let statement = crate::bitz::VirtualStatement::new(params, committed, map, &claim)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ statement: {error:?}")))?;
    let pcs = reduced_pcs(opener, &committed)?.with_native_policy(security.native_policy()?);
    let derived_rows = derived_bit_rows(spec, witness, &p, &opening_layout, hint.rows());
    let ood = ood.opening_claim(transcript, hint);
    let tag = fork_tag(transcript);
    let mut state = build_prover(REDUCED_SESSION, &tag);
    state.public_message(&proved.bridge_digest);
    BitZProver::new(params, WINDOW)
        .prove_virtual(
            &statement,
            &pcs,
            hint,
            &derived_rows,
            &mut state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ prove: {error:?}")))?;
    Ok(Proof::from_parts(
        proved.messages,
        Some(ReductionProof { mu_prime, nonce }),
        BitZOpeningProof {
            transcript: state.finish(),
            ood: ood.map(|claim| claim.round),
        },
    ))
}

/// Verifies a [`prove_reduced`] proof.
pub fn verify_reduced<T: Transcript + Send, S: RelationSpec>(
    transcript: &mut T,
    prepared: &PreparedRelation<S>,
    commitment: &Commitment,
    proof: &Proof,
) -> Result<(), ProtocolError> {
    let prefix = &prepared.prefix;
    let opener = &prepared.opener;
    let spec = &prefix.spec;
    let p = prepared.params();
    let binding_config = opener.binding_config()?;
    validate_commitment(&p, commitment, &binding_config)?;
    let security = &prefix.security;
    let reduction = security
        .reduction
        .ok_or(ProtocolError::UnsupportedProfile)?;
    let domains = spec.domains();
    let map = spec.map();
    let lift = proof
        .reduction
        .as_ref()
        .ok_or(ProtocolError::InvalidIntegerLift)?;
    check_proof_kernel(spec.kernel(), &proof.prefix.spartan)?;
    let (binding, ood) = bind_verifier_statement(
        transcript,
        prefix,
        opener,
        commitment,
        proof.bitz.ood.as_ref(),
    )?;
    if map.is_none() {
        bind_reduced_direct_session(transcript, opener);
    }
    let verified = verify_piop(transcript, prefix, &binding, &proof.prefix)?;
    let prime = &verified.prime;
    let row_weights = bitify::dense_row_weights(&verified.opening, &verified.table, prime)?;
    let col_weights: Vec<u128> = bitify::column_weights(&verified.opening, prime)?;
    if !step50_accepts_lift(
        &lift.mu_prime,
        verified.opening.claimed,
        prime.modulus_u128(),
        p.cells(),
    ) {
        return Err(ProtocolError::InvalidIntegerLift);
    }
    bind_claim_frame(
        transcript,
        spec,
        ClaimFrame {
            field: prime,
            binding: &binding,
            matrices_digest: &verified.matrices_digest,
            terminal_claim: &verified.terminal_claim,
            opening: &verified.opening,
            row_weights: &row_weights,
            col_weights: &col_weights,
            mu_prime: Some(&lift.mu_prime),
        },
    )?;
    verify_and_absorb_in_domain(
        transcript,
        domains.reduction_grinding,
        0,
        reduction.grinding,
        lift.nonce,
    )?;
    let reduced = sample_mod_q(
        transcript,
        domains.reduction_prime,
        reduction.min,
        reduction.max,
    )?;
    let (rows_reduced, cols_reduced, claimed_reduced) = step50_reduce(
        &row_weights,
        &col_weights,
        &lift.mu_prime,
        reduced.modulus_u128(),
    );
    let _step5 = tracing::info_span!("step5:open_verify").entered();
    let Some(map) = map else {
        let pcs = pcs_from_config(&opening_shape(&p)?, opener.verifier()?)?
            .with_native_policy(security.native_policy()?);
        let params = opening_params(&p, reduced.modulus_u128())?;
        let claim = LinearClaim::new(&params, rows_reduced, cols_reduced, claimed_reduced)
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
        let opening = proof.bitz();
        let ood = ood
            .opening_claim(transcript, packed_variables(&p)?, opening.ood.as_ref())
            .map_err(ProtocolError::Bitz)?;
        let tag = fork_tag(transcript);
        let mut state = build_verifier(REDUCED_DIRECT_SESSION, &tag, &opening.transcript);
        state.public_message(&verified.bridge_digest);
        return BitZVerifier::new(params, WINDOW)
            .verify(
                &claim,
                &pcs,
                Root(commitment.root),
                state,
                ood.as_ref().map(|claim| claim.as_claim()),
            )
            .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ verify: {error:?}")));
    };
    let opening_layout = spec.opening_layout();
    let derived_shape = Shape::new(opening_layout.row_vars, opening_layout.col_vars)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ derived shape: {error:?}")))?;
    let committed = Shape::new(p.row_vars, p.col_vars)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ shape: {error:?}")))?;
    let params = BitZParams::new(
        derived_shape,
        reduced.modulus_u128(),
        bitz_generator().into(),
    )
    .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ params: {error:?}")))?;
    let claim = LinearClaim::new(&params, rows_reduced, cols_reduced, claimed_reduced)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ claim: {error:?}")))?;
    let statement = crate::bitz::VirtualStatement::new(params, committed, map, &claim)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ statement: {error:?}")))?;
    let pcs = reduced_pcs(opener, &committed)?.with_native_policy(security.native_policy()?);
    let opening = proof.bitz();
    let ood = ood
        .opening_claim(transcript, packed_variables(&p)?, opening.ood.as_ref())
        .map_err(ProtocolError::Bitz)?;
    let tag = fork_tag(transcript);
    let mut state = build_verifier(REDUCED_SESSION, &tag, &opening.transcript);
    state.public_message(&verified.bridge_digest);
    BitZVerifier::new(params, WINDOW)
        .verify_virtual(
            &statement,
            &pcs,
            Root(commitment.root),
            state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ verify: {error:?}")))
}

/// PCS configuration shared by one-sided explicit contexts and resolved policies.
pub(crate) fn pcs_from_config(
    shape: &Shape,
    config: &dyn crate::ligerito_flock::LigeritoStatementConfig,
) -> Result<BitzPcs, ProtocolError> {
    use flock_core::pcs::ligerito::{ProverConfig, VerifierConfig};
    macro_rules! copy_config {
        ($ty:ident) => {
            $ty {
                recursive_steps: config.recursive_steps(),
                initial_log_msg_cols: config.initial_log_msg_cols(),
                initial_log_num_interleaved: config.initial_log_num_interleaved(),
                initial_k: config.initial_k(),
                log_inv_rates: config.log_inv_rates().to_vec(),
                recursive_log_msg_cols: config.recursive_log_msg_cols().to_vec(),
                recursive_ks: config.recursive_ks().to_vec(),
                queries: config.queries().to_vec(),
                grinding_bits: config.grinding_bits().to_vec(),
                fold_grinding_bits: config.fold_grinding_bits().to_vec(),
                ood_samples: config.ood_samples().to_vec(),
                deep_points: config.deep_points().to_vec(),
                projected_rs: config.projected_rs(),
                merkle_hash: config.merkle_hash(),
            }
        };
    }
    BitzPcs::from_configs(
        shape,
        copy_config!(ProverConfig),
        copy_config!(VerifierConfig),
    )
    .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ pcs: {error:?}")))
}

pub(crate) fn opening_shape(layout: &IntegerMatrixLayout) -> Result<Shape, ProtocolError> {
    Shape::new(layout.row_vars, layout.col_vars)
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ shape: {error:?}")))
}

pub(crate) fn opening_params(
    layout: &IntegerMatrixLayout,
    modulus: u128,
) -> Result<BitZParams, ProtocolError> {
    BitZParams::new(opening_shape(layout)?, modulus, bitz_generator().into())
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ params: {error:?}")))
}

// CM and linear SHA bind their relation and terminal claim before this fork.
const VIRTUAL_SESSION: &[u8] = b"bitz/bitz-opener/virtual/v1";

pub(crate) fn prove_virtual_opening<
    T: Transcript + Send,
    M: circuit::linear_map::binary::VirtualMap,
>(
    transcript: &mut T,
    statement: &crate::bitz::VirtualStatement<'_, M>,
    pcs: &BitzPcs,
    hint: &FlockCommitHint,
    derived_rows: &[Vec<u64>],
    ood: crate::ligerito_flock::ProverOod,
) -> Result<BitZOpeningProof, ProtocolError> {
    let ood = ood.opening_claim(transcript, hint);
    let mut state = build_prover(VIRTUAL_SESSION, &fork_tag(transcript));
    BitZProver::new(*statement.claim_params(), WINDOW)
        .prove_virtual(
            statement,
            pcs,
            hint,
            derived_rows,
            &mut state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ prove: {error:?}")))?;
    Ok(BitZOpeningProof {
        transcript: state.finish(),
        ood: ood.map(|claim| claim.round),
    })
}

pub(crate) fn verify_virtual_opening<
    T: Transcript + Send,
    M: circuit::linear_map::binary::VirtualMap,
>(
    transcript: &mut T,
    statement: &crate::bitz::VirtualStatement<'_, M>,
    pcs: &BitzPcs,
    commitment: &Commitment,
    proof: &BitZOpeningProof,
    ood: crate::ligerito_flock::VerifierOod,
) -> Result<(), ProtocolError> {
    let packed_vars = statement
        .committed_shape()
        .log_bits()
        .checked_sub(crate::ligerito::LOG_PACKING)
        .ok_or(ProtocolError::InvalidGeometry)?;
    let ood = ood
        .opening_claim(transcript, packed_vars, proof.ood.as_ref())
        .map_err(ProtocolError::Bitz)?;
    let state = build_verifier(VIRTUAL_SESSION, &fork_tag(transcript), &proof.transcript);
    BitZVerifier::new(*statement.claim_params(), WINDOW)
        .verify_virtual(
            statement,
            pcs,
            Root(commitment.root),
            state,
            ood.as_ref().map(|claim| claim.as_claim()),
        )
        .map_err(|error| ProtocolError::LigeritoConfig(format!("BitZ verify: {error:?}")))
}
