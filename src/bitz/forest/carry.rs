//! The preceding layer closes with A₀,A₁ before folding on the new
//! leading coordinate. Those are exactly the next layer's first
//! endpoints, before multiplication by the leading equality factor.
//! Read the two unweighted slots before the arena is overwritten.
//! Only the quadratic coefficient D remains to be computed.
//! For E and O the children, D = Σ w (E₀ + E₁)(O₀ + O₁).
//! At level 2 remove the diagonal terms as well and add A₀ + A₁ once.

use super::*;

impl Forest<'_> {
    // At level 2 the input claim's coordinate zero was just used to
    // combine two known evaluations. Keep only the cross pairs.
    pub(super) fn level2_cross(&self, external: &[Gf], prev: [Gf; 2], send_one: bool) -> (Gf, Gf) {
        let w = transposed_eq(&eq_table(&external[..self.s]));
        let ey = eq_table(&external[self.s..external.len() - 1]);
        let rows = ey.len();
        let data = self.nibbles().unwrap();
        assert_eq!(rows, 1 << (self.t - 4));
        let BitSelectors::Pairs(sel) = BitSelectors::new(2, 1, false) else {
            unreachable!()
        };
        let parts: Vec<Gf> = cfg_into_iter!(0..rows)
            .map(|y| {
                let mut lh = [Gf::zero(); 256];
                let mut hl = [Gf::zero(); 256];
                let mut idx = [[0u8; 64]; 4];
                for g in 0..w.len() / 64 {
                    nibble::select_pairs(data.block(y, g), &sel, &mut idx);
                    let weights = &w[64 * g..64 * g + 64];
                    kernels::scatter_add(&mut lh, &idx[2], weights);
                    kernels::scatter_add(&mut hl, &idx[3], weights);
                }
                let mut t = [[Gf::zero(); 16]; 4];
                for b in 0..4 {
                    self.leaf_products(2, y + rows * b, &mut t[b]);
                }
                (kernels::contract(&t[0], &t[3], &lh) + kernels::contract(&t[1], &t[2], &hl))
                    * ey[y]
            })
            .collect();
        let inf = parts.into_iter().fold(prev[0] + prev[1], |a, b| a + b);
        (prev[usize::from(send_one)], inf)
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    pub(super) fn level3_diff(
        &self,
        tables: &Tables,
        eq_c: &[Gf],
        eq_y: &[Gf],
        prev: [Gf; 2],
        send_one: bool,
    ) -> (Gf, Gf) {
        let w = transposed_weights(eq_c);
        let rows = eq_y.len();
        let sel = nibble::jit_selectors(3);
        let nib = self.nibbles().map(|n| (n, &sel));
        let parts: Vec<Gf> = cfg_into_iter!(0..rows)
            .map(|y| {
                let t: [&[Gf; 256]; 4] =
                    std::array::from_fn(|b| tables.at(y + rows * b).try_into().unwrap());
                let mut sum = kernels::Sums::zero();
                for g in 0..w.len() / 64 {
                    let [a, c] = self.jit_patterns(3, y, g, nib);
                    let [b, d] = self.jit_patterns(3, y + rows, g, nib);
                    kernels::neon::difference(t, &[a, b, c, d], &w[g * 64..g * 64 + 64], &mut sum);
                }
                sum.finish().1 * eq_y[y]
            })
            .collect();
        (
            prev[usize::from(send_one)],
            parts.into_iter().fold(Gf::zero(), |a, b| a + b),
        )
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
impl Forest<'_> {
    pub(super) fn dense_cross(
        &self,
        ps: &mut ProverState,
        ell: usize,
        point: Point,
        arena: &mut Vec<Gf>,
        tables: Option<&Tables>,
    ) -> (Point, Gf) {
        // This path is used only below the root. The preceding dense
        // layer has released its column weights and left its final
        // evaluations at the first entries of its two halves.
        let prior = &arena[self.upper_region(ell + 1)];
        let z = point[0];
        let endpoint = prior[usize::from(z == Gf::zero()) * (prior.len() / 2)];
        let external: Vec<_> = point.iter().rev().copied().collect();
        let wc = eq_table(&external[..self.s]);
        let wy = eq_table(&external[self.s..external.len() - 1]);
        let cols = wc.len();
        let rows = wy.len();
        let n = rows * cols;
        let window = if ell == 4 {
            0..4 * n
        } else {
            self.upper_region(ell)
        };
        let parts: Vec<Gf> = if ell == 4 {
            // Fuse the remaining coefficient into the rebuild, reading
            // each tile while its four quarters are still in cache.
            let tab = tables.unwrap();
            arena.clear();
            let spare = &mut arena.spare_capacity_mut()[..4 * n];
            let (e0, rest) = spare.split_at_mut(n);
            let (e1, rest) = rest.split_at_mut(n);
            let (o0, o1) = rest.split_at_mut(n);
            let sel = nibble::jit_selectors(3);
            let nib = self.nibbles().map(|n| (n, &sel));
            let parts = cfg_chunks_mut!(e0, cols)
                .zip(cfg_chunks_mut!(e1, cols))
                .zip(cfg_chunks_mut!(o0, cols))
                .zip(cfg_chunks_mut!(o1, cols))
                .enumerate()
                .map(|(y, (((a, b), c), d))| {
                    let mut out = [a, b, c, d];
                    let mut sum = Gf::zero();
                    for start in (0..cols).step_by(512) {
                        let end = cols.min(start + 512);
                        for (i, dst) in out.iter_mut().enumerate() {
                            let j = y + i * rows;
                            let pair = [tab.at(j), tab.at(j + 4 * rows)];
                            for off in (start..end).step_by(64) {
                                let pats = self.jit_patterns(3, j, off / 64, nib);
                                kernels::jit_product_group(pair, &pats, &mut dst[off..off + 64]);
                            }
                        }
                        // SAFETY: every group in the tile was written immediately above.
                        let [a, b, c, d] = out.each_ref().map(|r| unsafe {
                            std::slice::from_raw_parts(
                                r[start..end].as_ptr().cast::<Gf>(),
                                end - start,
                            )
                        });
                        sum += kernels::neon::dense_difference(a, b, c, d, &wc[start..end]);
                    }
                    wy[y] * sum
                })
                .collect();
            // SAFETY: all four quarters are fully initialized.
            unsafe { arena.set_len(4 * n) };
            parts
        } else {
            let data = &arena[window.clone()];
            cfg_into_iter!(0..rows)
                .map(|y| {
                    let [a, b, c, d] = std::array::from_fn(|b| {
                        &data[(b * rows + y) * cols..(b * rows + y + 1) * cols]
                    });
                    wy[y] * kernels::neon::dense_difference(a, b, c, d, &wc)
                })
                .collect()
        };
        let inf = parts.into_iter().fold(Gf::zero(), |a, b| a + b);
        ps.prover_message(&[endpoint, inf]);
        let r: Gf = ps.native_scalar(super::super::grinding::Stage::GkrRound);
        let (l, h) = arena[window].split_at_mut(2 * n);
        prove_dense_rounds(
            ps,
            point,
            l,
            h,
            1,
            Some(r),
            eq_factor(r, z),
            VecDeque::from([r]),
            self.s,
            self.weighing,
        )
    }
}
