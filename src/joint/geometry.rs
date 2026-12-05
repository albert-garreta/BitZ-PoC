//! The virtual concatenation of two committed packed witnesses.
//!
//! Both witnesses are committed with the same Reed–Solomon code at the same
//! number of positions, `2^position_log`; witness `b` has `2^lane_logs[b]`
//! lanes per position. The virtual witness has 16 lanes per position: lanes
//! `0..8` hold witness 0, lanes `8..16` witness 1, each padded with public
//! zero lanes. Packed word `(g << k) | l` of witness `b` (position `g`, lane
//! `l`) is virtual word `(g << 4) + offset(b) + l`.
use super::{Error, Gf};
use flock_core::{
    field::Gf128 as F,
    merkle,
    pcs::{commit::PcsParams, ligerito},
};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

#[derive(Clone, Debug)]
pub(crate) struct Geometry {
    pub logs: [usize; 2],
    pub physical_logs: [usize; 2],
    pub position_log: usize,
    pub lane_logs: [usize; 2],
    pub virtual_lane_log: usize,
}

impl Geometry {
    pub fn new(logs: [usize; 2]) -> Result<Self, Error> {
        if logs.iter().any(|&n| !(9..=27).contains(&n)) {
            return Err(Error::Invalid("packed witness logarithm outside 9..=27"));
        }
        let position_log = logs[0].max(logs[1]) - 3;
        let physical_logs = logs.map(|l| l.max(position_log));
        let lane_logs = physical_logs.map(|l| l - position_log);
        let virtual_lane_log = 4;
        Ok(Self {
            logs,
            physical_logs,
            position_log,
            lane_logs,
            virtual_lane_log,
        })
    }
    pub fn packed_log(&self) -> usize {
        self.position_log + self.virtual_lane_log
    }
    pub fn bit_log(&self) -> usize {
        self.packed_log() + 7
    }
    pub fn lanes(&self) -> usize {
        1 << self.virtual_lane_log
    }
    pub fn offset(&self, branch: usize) -> usize {
        branch << (self.virtual_lane_log - 1)
    }
    #[cfg(test)]
    pub fn embed(&self, branch: usize, original: usize) -> usize {
        let k = self.lane_logs[branch];
        ((original >> k) << self.virtual_lane_log)
            + self.offset(branch)
            + (original & ((1 << k) - 1))
    }
    pub fn project_point(&self, branch: usize, point: &[F]) -> (Vec<F>, F) {
        let k = self.lane_logs[branch];
        let mut original = point[..7 + k].to_vec();
        let high = self.logs[branch] - k;
        original.extend_from_slice(&point[11..11 + high]);
        let mut padding = F::ONE;
        for j in k..self.virtual_lane_log {
            padding *= if branch == 1 && j == self.virtual_lane_log - 1 {
                point[7 + j]
            } else {
                F::ONE + point[7 + j]
            };
        }
        for &r in &point[11 + high..] {
            padding *= F::ONE + r;
        }
        (original, padding)
    }
    /// Commitment parameters of one branch, committing at `log_inv_rate` —
    /// the prepared Ligerito selection's level-0 rate. `profile` is inert
    /// here: the hybrid path never consults flock's embedded profiles, its
    /// opener configuration is the prepared Ligerito resolver; `commit` reads
    /// only `m`, `log_inv_rate`, `log_batch_size` and `merkle_hash`.
    #[cfg_attr(not(feature = "hybrid"), allow(dead_code))]
    pub fn params(&self, branch: usize, log_inv_rate: usize) -> PcsParams {
        PcsParams {
            m: self.physical_logs[branch] + 7,
            log_inv_rate,
            log_batch_size: self.lane_logs[branch],
            profile: ligerito::LigeritoProfile::Secure,
            merkle_hash: merkle::HashKind::Blake3,
        }
    }
    /// H_r = eq(r,.) minus its restrictions to the two logical supports.
    /// In characteristic two subtraction is addition. This represents the
    /// padding mask with exactly three equality bases, without a dense mask.
    pub(crate) fn padding_bases(&self, r: Vec<Gf>, eta: Gf) -> Vec<(Vec<Gf>, Gf)> {
        let mut bases = vec![(r.clone(), eta)];
        for branch in 0..2 {
            let k = self.lane_logs[branch];
            let high = self.logs[branch] - k;
            let mut clamped = r.clone();
            let mut scale = eta;
            for coordinate in (k..4).chain(4 + high..self.packed_log()) {
                let bit = coordinate == 3 && branch == 1;
                scale *= if bit {
                    r[coordinate]
                } else {
                    Gf::one() + r[coordinate]
                };
                clamped[coordinate] = if bit { Gf::one() } else { Gf::zero() };
            }
            bases.push((clamped, scale));
        }
        bases
    }
    pub fn virtual_packed(&self, sources: [&[F]; 2]) -> Vec<F> {
        let lanes = self.lanes();
        let mut out = vec![F::ZERO; 1 << self.packed_log()];
        // One lane group per position: `embed` places word `(g << k) | l`
        // of branch `b` at lane `offset(b) + l` of group `g`.
        crate::utils::cfg_chunks_mut!(out, lanes)
            .enumerate()
            .for_each(|(g, group)| {
                for branch in 0..2 {
                    let k = self.lane_logs[branch];
                    let start = self.offset(branch);
                    let words = &sources[branch][g << k..(g + 1) << k];
                    group[start..start + words.len()].copy_from_slice(words);
                }
            });
        out
    }
}

impl Geometry {
    /// The virtual point of witness `branch`'s packed point `point`
    /// (`physical_logs[branch]` coordinates): the multilinear extension of
    /// the virtual witness there equals witness `branch`'s at `point`.
    pub fn embed_packed_point(&self, branch: usize, point: &[Gf]) -> Vec<Gf> {
        let k = self.lane_logs[branch];
        assert_eq!(point.len(), k + self.position_log, "packed point arity");
        let mut out = Vec::with_capacity(self.packed_log());
        out.extend_from_slice(&point[..k]);
        for lane_bit in k..self.virtual_lane_log {
            let one = branch == 1 && lane_bit == self.virtual_lane_log - 1;
            out.push(if one { Gf::one() } else { Gf::zero() });
        }
        out.extend_from_slice(&point[k..]);
        out
    }
}
