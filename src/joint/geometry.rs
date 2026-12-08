//! The virtual concatenation of committed packed witnesses.
//!
//! The witnesses are committed with the same Reed–Solomon code at the same
//! number of positions, `2^position_log`; witness `b` has `2^lane_logs[b]`
//! lanes per position. The virtual witness has 16 lanes per position. With
//! two witnesses, lanes `0..8` hold witness 0 and lanes `8..16` witness 1,
//! each padded with public zero lanes; more witnesses take disjoint aligned
//! lane slices, largest first. Packed word `(g << k) | l` of witness `b`
//! (position `g`, lane `l`) is virtual word `(g << 4) + offset(b) + l`.
use super::{Error, Gf};
use crate::transcript::traits::Transcript;
use flock_core::{
    field::Gf128 as F,
    merkle,
    pcs::{commit::PcsParams, ligerito},
};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Geometry<const N: usize = 2> {
    /// Logical packed-word support authenticated by the zero-padding claim.
    pub logs: [usize; N],
    /// Packed-word capacities used to derive the physical commitment geometry.
    pub allocation_logs: [usize; N],
    pub physical_logs: [usize; N],
    pub position_log: usize,
    pub lane_logs: [usize; N],
    pub virtual_lane_log: usize,
    pub offsets: [usize; N],
}

impl<const N: usize> Geometry<N> {
    pub fn new(logs: [usize; N]) -> Result<Self, Error> {
        if N == 0 || logs.iter().any(|&n| !(9..=27).contains(&n)) {
            return Err(Error::Invalid("packed witness logarithm outside 9..=27"));
        }
        Self::with_allocation_logs(logs, logs)
    }

    /// Retain a larger commitment allocation while proving that every word
    /// outside each logical support is zero. Equal arrays give exactly `new`.
    /// Logical logs down to seven support a single Falcon-512 signature.
    pub fn with_allocation_logs(
        logs: [usize; N],
        allocation_logs: [usize; N],
    ) -> Result<Self, Error> {
        if N == 0
            || logs.iter().any(|&n| !(7..=27).contains(&n))
            || allocation_logs.iter().any(|&n| !(9..=27).contains(&n))
            || logs.iter().zip(allocation_logs).any(|(&l, a)| l > a)
        {
            return Err(Error::Invalid(
                "logical or allocated packed witness logarithm",
            ));
        }
        let mut position_log = *allocation_logs.iter().max().expect("nonempty geometry") - 3;
        // Additional sources can require a taller common row domain. Keep the
        // established sixteen virtual lanes, shrinking each branch's lane slice
        // until all sources fit. Two-source layouts retain their exact geometry.
        if N > 16 {
            return Err(Error::Invalid("too many shared opening sources"));
        }
        while N != 2
            && allocation_logs
                .iter()
                .map(|&l| 1usize << l.saturating_sub(position_log))
                .sum::<usize>()
                > 16
        {
            position_log += 1;
        }
        let physical_logs = allocation_logs.map(|l| l.max(position_log));
        let lane_logs = physical_logs.map(|l| l - position_log);
        let virtual_lane_log = 4;
        let mut offsets = [0; N];
        if N == 2 {
            // Preserve the established two-root layout and transcript.
            offsets[1] = 8;
        } else {
            // Largest first keeps every power-of-two slice aligned. Falcon's
            // A/K16/K4 widths depend on the prepared circuit capacities.
            let mut order: Vec<_> = (0..N).collect();
            order.sort_by_key(|&i| std::cmp::Reverse(lane_logs[i]));
            let mut next = 0;
            for branch in order {
                offsets[branch] = next;
                next += 1 << lane_logs[branch];
            }
            if next > 16 {
                return Err(Error::Invalid("too many shared opening lanes"));
            }
        }
        Ok(Self {
            logs,
            allocation_logs,
            physical_logs,
            position_log,
            lane_logs,
            virtual_lane_log,
            offsets,
        })
    }

    #[cfg_attr(not(feature = "hybrid"), allow(dead_code))]
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if *self != Self::with_allocation_logs(self.logs, self.allocation_logs)? {
            return Err(Error::Invalid("joint source geometry"));
        }
        Ok(())
    }

    /// Existing geometries add no bytes. Explicitly enlarged allocations bind
    /// both arrays before challenges, independently of the caller's statement.
    pub(crate) fn bind_allocation(&self, t: &mut impl Transcript) {
        if self.logs != self.allocation_logs {
            t.absorb_slice(b"hybrid/source-geometry/logical-allocation/v1");
            t.absorb_slice(&(N as u64).to_le_bytes());
            for (&logical, allocated) in self.logs.iter().zip(self.allocation_logs) {
                t.absorb_slice(&(logical as u64).to_le_bytes());
                t.absorb_slice(&(allocated as u64).to_le_bytes());
            }
        }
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
        self.offsets[branch]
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
            padding *= if self.offset(branch) >> j & 1 == 1 {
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
    /// H_r = eq(r,.) minus its restrictions to the disjoint logical supports.
    /// In characteristic two subtraction is addition. The padding mask needs
    /// N+1 equality bases and no dense mask.
    pub(crate) fn padding_bases(&self, r: Vec<Gf>, eta: Gf) -> Vec<(Vec<Gf>, Gf)> {
        let mut bases = vec![(r.clone(), eta)];
        for branch in 0..N {
            let k = self.lane_logs[branch];
            let high = self.logs[branch] - k;
            let mut clamped = r.clone();
            let mut scale = eta;
            for coordinate in (k..4).chain(4 + high..self.packed_log()) {
                let bit = coordinate < 4 && self.offset(branch) >> coordinate & 1 == 1;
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

    /// Add the sum of `padding_bases(point, eta)` without traversing the
    /// virtual domain once per branch. At Boolean indices the restricted
    /// bases cancel the full equality basis exactly on the disjoint logical
    /// supports, leaving `eta * eq(point, index)` only on padding.
    pub(crate) fn add_padding_basis(&self, basis: &mut [F], point: &[Gf], eta: Gf) {
        use super::sumcheck::eq_table;

        assert_eq!(point.len(), self.packed_log());
        assert_eq!(basis.len(), 1 << point.len());
        let lanes = self.lanes();
        let mut live_groups = vec![0usize; lanes];
        let mut min_group_log = self.position_log;
        for branch in 0..N {
            let group_log = self.logs[branch] - self.lane_logs[branch];
            min_group_log = min_group_log.min(group_log);
            let start = self.offset(branch);
            let width = 1 << self.lane_logs[branch];
            live_groups[start..start + width].fill(1 << group_log);
        }
        // Every support boundary is a multiple of the block size in groups,
        // so a lane is either live throughout a block or padded throughout.
        // Splitting the equality table also avoids another full-domain table.
        let block_log = self
            .packed_log()
            .min(12)
            .min(self.virtual_lane_log + min_group_log);
        let block = 1 << block_log;
        let tail = eq_table(&point[..block_log]);
        let mut head = eq_table(&point[block_log..]);
        for scale in &mut head {
            *scale *= eta;
        }
        crate::utils::cfg_chunks_mut!(basis, block)
            .enumerate()
            .for_each(|(hi, chunk)| {
                let first_group = hi * (block / lanes);
                let mut padded_lanes = [0usize; 16];
                let mut count = 0;
                for (lane, &live) in live_groups.iter().enumerate() {
                    if first_group >= live {
                        padded_lanes[count] = lane;
                        count += 1;
                    }
                }
                if count == 0 {
                    return;
                }
                let scale = head[hi];
                for (group, values) in chunk.chunks_exact_mut(lanes).enumerate() {
                    for &lane in &padded_lanes[..count] {
                        values[lane] += scale * tail[group * lanes + lane];
                    }
                }
            });
    }

    pub fn virtual_packed(&self, sources: [&[F]; N]) -> Vec<F> {
        let lanes = self.lanes();
        let mut out = vec![F::ZERO; 1 << self.packed_log()];
        // One lane group per position: `embed` places word `(g << k) | l`
        // of branch `b` at lane `offset(b) + l` of group `g`.
        crate::utils::cfg_chunks_mut!(out, lanes)
            .enumerate()
            .for_each(|(g, group)| {
                for branch in 0..N {
                    let k = self.lane_logs[branch];
                    let start = self.offset(branch);
                    let words = &sources[branch][g << k..(g + 1) << k];
                    group[start..start + words.len()].copy_from_slice(words);
                }
            });
        out
    }
}

impl<const N: usize> Geometry<N> {
    /// The virtual point of witness `branch`'s packed point `point`
    /// (`physical_logs[branch]` coordinates): the multilinear extension of
    /// the virtual witness there equals witness `branch`'s at `point`.
    pub fn embed_packed_point(&self, branch: usize, point: &[Gf]) -> Vec<Gf> {
        let k = self.lane_logs[branch];
        assert_eq!(point.len(), k + self.position_log, "packed point arity");
        let mut out = Vec::with_capacity(self.packed_log());
        out.extend_from_slice(&point[..k]);
        for lane_bit in k..self.virtual_lane_log {
            let one = self.offset(branch) >> lane_bit & 1 == 1;
            out.push(if one { Gf::one() } else { Gf::zero() });
        }
        out.extend_from_slice(&point[k..]);
        out
    }
}
