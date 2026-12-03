use crate::piop::spartan::protocol::bitz_opener::BitZOpeningProof;
use super::{Result, Sha256EcdsaProof, error};
use crate::piop::spartan::SpartanField as _;
use crate::{
    piop::spartan::{
        SpartanField,
        u32_mul_relation::SpartanBitzField as F,
        sumcheck::{OuterSumcheckProof, SumcheckProof},
    },
    proof_codec::{Reader, Writer},
};
use field::Uint;

const MAGIC: &[u8] = b"BITZSW02";

impl Sha256EcdsaProof {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.bytes(MAGIC);
        let field = field::FpCtx::from_prime_u128(self.modulus);
        w.u128(self.modulus);
        w.bytes(&self.initial_nonce.to_le_bytes());
        w.bytes(&self.batch_nonce.to_le_bytes());
        write_rounds(&mut w, &self.outer.sumcheck, &field);
        for x in [
            &self.outer.az_mle_claim,
            &self.outer.bz_mle_claim,
            &self.outer.cz_mle_claim,
        ] {
            w.u128(u128::from(field.to_integer(x)));
        }
        write_nonces(&mut w, &self.outer_nonces);
        write_rounds(&mut w, &self.inner, &field);
        write_nonces(&mut w, &self.inner_nonces);
        let opening = self.opening.to_bytes();
        w.len(opening.len());
        w.bytes(&opening);
        w.into_vec()
    }

    /// Bytes of each part of [`Self::to_bytes`], in its order (diagnostic
    /// only): the header (magic, modulus, two nonces), each sumcheck with its
    /// claims, each nonce list, and the opening with its length prefix.
    pub fn size_parts(&self) -> Vec<(&'static str, usize)> {
        let field = field::FpCtx::from_prime_u128(self.modulus);
        let part = |write: &dyn Fn(&mut Writer)| {
            let mut w = Writer::new();
            write(&mut w);
            w.into_vec().len()
        };
        let outer = part(&|w| {
            write_rounds(w, &self.outer.sumcheck, &field);
            for x in [
                &self.outer.az_mle_claim,
                &self.outer.bz_mle_claim,
                &self.outer.cz_mle_claim,
            ] {
                w.u128(u128::from(field.to_integer(x)));
            }
        });
        vec![
            ("header", MAGIC.len() + 16 + 8 + 8),
            ("outer sumcheck", outer),
            ("outer nonces", part(&|w| write_nonces(w, &self.outer_nonces))),
            ("inner sumcheck", part(&|w| write_rounds(w, &self.inner, &field))),
            ("inner nonces", part(&|w| write_nonces(w, &self.inner_nonces))),
            ("opening", 8 + self.opening.to_bytes().len()),
        ]
    }

    /// [`Self::to_bytes`]'s length by part (diagnostic only): Spartan's parts
    /// of [`Self::size_parts`], then the opening's length prefix and stream
    /// lengths, its narg string by prover stage, the Ligerito proof's parts
    /// and Round 0. `marks` are the size marks recorded while proving
    /// ([`crate::bitz::record_size_marks`]); `extension` says whether the
    /// Ligerito values are over GF(2^256). The parts sum to the encoded
    /// length; `None` if the marks or the Ligerito proof do not fit it.
    pub fn size_breakdown(
        &self,
        extension: bool,
        marks: &[(&'static str, usize, usize)],
    ) -> Option<Vec<(String, usize)>> {
        let mut parts: Vec<(String, usize)> = self
            .size_parts()
            .into_iter()
            .filter(|&(part, _)| part != "opening")
            .map(|(part, bytes)| (format!("spartan:{part}"), bytes))
            .collect();
        let transcript = &self.opening.transcript;
        let narg = transcript.narg_string.len();
        let hints = &transcript.hints;
        parts.push(("opening:framing".into(), 8 + 16));
        let mut previous = 0;
        for &(stage, written, _) in marks {
            parts.push((format!("narg:{stage}"), written.checked_sub(previous)?));
            previous = written;
        }
        parts.push(("narg:rest".into(), narg.checked_sub(previous)?));
        for (part, bytes) in crate::bitz::pcs::ligerito_hint_parts(hints, extension)? {
            parts.push((format!("ligerito:{part}"), bytes));
        }
        let round0 = self.opening.to_bytes().len().checked_sub(16 + narg + hints.len())?;
        parts.push(("opening:round-0 OOD".into(), round0));
        Some(parts)
    }

    /// The encoded modulus is only a decoding context. Verification independently
    /// re-derives it from the bound commitment, relation and public statement.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes);
        if r.take(MAGIC.len()).map_err(error)? != MAGIC {
            return Err(error("invalid proof version"));
        }
        let q = r.u128().map_err(error)?;
        if !super::relation::MODULUS_RANGE.contains(&q) {
            return Err(error("invalid encoded modulus"));
        }
        let cfg = F::make_cfg(&Uint::from(q)).map_err(|_| error("invalid encoded field"))?;
        F::validate_config(&cfg).map_err(error)?;
        let initial_nonce = u64::from_le_bytes(r.take(8).map_err(error)?.try_into().unwrap());
        let batch_nonce = u64::from_le_bytes(r.take(8).map_err(error)?.try_into().unwrap());
        let sumcheck = read_rounds(&mut r, q, &cfg)?;
        let az_mle_claim = read_field(&mut r, q, &cfg)?;
        let bz_mle_claim = read_field(&mut r, q, &cfg)?;
        let cz_mle_claim = read_field(&mut r, q, &cfg)?;
        let outer_nonces = read_nonces(&mut r)?;
        let inner = read_rounds(&mut r, q, &cfg)?;
        let inner_nonces = read_nonces(&mut r)?;
        let len = r.len().map_err(error)?;
        let opening = BitZOpeningProof::from_bytes(r.take(len).map_err(error)?)
            .ok_or_else(|| error("malformed BitZ opening"))?;
        if r.remaining() != 0 {
            return Err(error("trailing proof bytes"));
        }
        Ok(Self {
            modulus: q,
            initial_nonce,
            batch_nonce,
            outer: OuterSumcheckProof {
                sumcheck,
                az_mle_claim,
                bz_mle_claim,
                cz_mle_claim,
            },
            outer_nonces,
            inner,
            inner_nonces,
            opening,
        })
    }
}

fn write_rounds<const C: usize>(
    w: &mut Writer,
    proof: &SumcheckProof<F, C>,
    field: &field::FpCtx<2>,
) {
    w.len(proof.round_polynomials.len());
    for round in &proof.round_polynomials {
        for x in round {
            w.u128(u128::from(field.to_integer(x)));
        }
    }
}
fn read_field(
    r: &mut Reader<'_>,
    q: u128,
    cfg: &<F as crate::piop::spartan::SpartanField>::Config,
) -> Result<F> {
    let x = r.u128().map_err(error)?;
    if x >= q {
        return Err(error("noncanonical field element"));
    }
    Ok(F::from_with_cfg(x, cfg))
}
fn read_rounds<const C: usize>(
    r: &mut Reader<'_>,
    q: u128,
    cfg: &<F as crate::piop::spartan::SpartanField>::Config,
) -> Result<SumcheckProof<F, C>> {
    let len = r.len().map_err(error)?;
    if len > 31 || len > r.remaining() / (16 * C) {
        return Err(error("invalid sumcheck length"));
    }
    let mut round_polynomials = Vec::with_capacity(len);
    for _ in 0..len {
        let mut round = std::array::from_fn(|_| F::zero_with_cfg(cfg));
        for x in &mut round {
            *x = read_field(r, q, cfg)?;
        }
        round_polynomials.push(round);
    }
    Ok(SumcheckProof { round_polynomials })
}
fn write_nonces(w: &mut Writer, nonces: &[u64]) {
    w.len(nonces.len());
    for nonce in nonces {
        w.bytes(&nonce.to_le_bytes());
    }
}
fn read_nonces(r: &mut Reader<'_>) -> Result<Vec<u64>> {
    let len = r.len().map_err(error)?;
    if len > 31 || len > r.remaining() / 8 {
        return Err(error("invalid nonce count"));
    }
    (0..len)
        .map(|_| {
            Ok(u64::from_le_bytes(
                r.take(8).map_err(error)?.try_into().unwrap(),
            ))
        })
        .collect()
}
