//! Claims on the model and the model owner's commitment.
//!
//! The protocol ends with a handful of linear claims on the integer model:
//!
//! * for a dense layer, `M̃(ρ, r) = ∑_{g, j} eq(ρ, g)·eq(r, pos(j))·M[g, j]`
//!   (`pos` the position of input feature `j` in the layer's input space);
//! * for the convolution, `∑_{t,c,u,v} K[t,c,u,v]·eq(r_T, t)·eq(r'_C, c)·
//!   G_y(u)·G_x(v)`, where `G_y(u) = ∑_y eq(r_Y, y)·eq(r'_Y, s·y + u)` over
//!   the output rows `y` that read a real pixel (and `G_x` alike): the
//!   multilinear extension of the unrolled convolution at `(r, r')`;
//! * for a bias, `b̃(p) = ∑_g eq(p, pos(g))·b[g]`.
//!
//! With a public model the verifier evaluates them. With a committed model
//! ([`WeightLayout`]) they are opened against one BitZ commitment of the
//! model owner. Its columns are vectors over a common index space `x ∈
//! {0,1}^m` of `B`-bit entries (BitZ rows are `(x, bit)`): one column per
//! output of every dense layer (its row of the matrix, by input position),
//! one for the kernel, and the limbs of every bias vector. Entries are
//! stored with an offset (`2^(B−1)` for weights, `2^(bits−1)` for a bias),
//! so that they are non-negative.
//!
//! Every claim is then `⟨u_t ⊗ z_t, stored⟩ = y_t` with a column functional
//! `u_t` and a row functional `z_t` that is a tensor of small factors. One
//! sumcheck over `x` for `∑_t β^t·∑_x F_t(x)·z_t(x)`, `F_t = ∑_c u_t[c]·
//! stored[c]`, moves all of them to one point `x*`; the values `F_t(x*)` are
//! claims with the common row functional `eq(x*, ·)`, and a random
//! combination of them is one tensor claim.

use bitz::IntegerMatrixLayout;
use bitz::ligerito_flock::FlockCommitHint;
use bitz::piop::spartan::protocol::bitz_opener::{
    BitZLigerito, BitZOpener, Commitment, ExternalProverRound0, ExternalVerifierRound0,
};
use bitz::transcript::traits::Transcript;
use rayon::prelude::*;

use crate::circuit::{ConvGeometry, Model, ceil_log2};
use crate::ckks::Crt;
use crate::hq::{H, Hq};
use crate::lift::{TensorOpening, fold_columns, lift_all, prove_tensor, verify_tensor};
use crate::sumcheck::{prove_products, verify_rounds};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    /// The matrix of a dense layer at (outputs, input positions).
    Dense { layer: usize },
    /// The first layer's kernel at (output positions, input positions).
    Conv,
    /// The bias of a layer at its output positions.
    Bias { layer: usize },
}

#[derive(Clone, Debug)]
pub struct WeightClaim {
    pub kind: ClaimKind,
    /// The point over the outputs.
    pub outputs: Vec<H>,
    /// The point over the inputs (empty for a bias).
    pub inputs: Vec<H>,
    pub value: H,
}

fn sum(hq: &Hq, values: &[H]) -> H {
    values.iter().fold(H::ZERO, |acc, value| hq.add(&acc, value))
}

/// The positions of the input features of a layer.
fn input_positions(model: &Model, layer: usize) -> &[u32] {
    if layer == 0 { &model.in_pos } else { &model.layers[layer - 1].out_pos }
}

fn input_bits(model: &Model, layer: usize) -> usize {
    if layer == 0 { model.in_bits } else { model.layers[layer - 1].out_bits }
}

/// The factors of the convolution's functional on the kernel, in the order
/// of the kernel's index fields from the least significant: `G_x`, `G_y`
/// (zero-padded to `2^γf`), `eq(r'_C, ·)`, `eq(r_T, ·)`.
pub fn conv_factors(hq: &Hq, geometry: &ConvGeometry, outputs: &[H], inputs: &[H]) -> [Vec<H>; 4] {
    let (to, ti) = (geometry.theta_out, geometry.theta_in);
    assert_eq!(outputs.len(), geometry.gamma_t + 2 * to);
    assert_eq!(inputs.len(), geometry.gamma_c + 2 * ti);
    let axis = |out_point: &[H], in_point: &[H]| -> Vec<H> {
        let (eq_out, eq_in) = (hq.eq_table(out_point), hq.eq_table(in_point));
        let mut table = vec![H::ZERO; 1 << geometry.gamma_f];
        for (u, slot) in table.iter_mut().enumerate().take(geometry.f) {
            for y in 0..geometry.m {
                let read = geometry.stride * y + u;
                if read < geometry.pad || read - geometry.pad >= geometry.h {
                    continue;
                }
                *slot = hq.add(slot, &hq.mul(&eq_out[y], &eq_in[read]));
            }
        }
        table
    };
    [
        axis(&outputs[..to], &inputs[..ti]),
        axis(&outputs[to..2 * to], &inputs[ti..2 * ti]),
        hq.eq_table(&inputs[2 * ti..]),
        hq.eq_table(&outputs[2 * to..]),
    ]
}

/// The tensor of the factors: entry `x` with field `k` of `x` indexing
/// factor `k`.
fn tensor(hq: &Hq, factors: &[Vec<H>]) -> Vec<H> {
    let mut table = vec![hq.one()];
    for factor in factors {
        let mut next = Vec::with_capacity(table.len() * factor.len());
        for high in factor {
            next.extend(table.iter().map(|low| hq.mul(low, high)));
        }
        table = next;
    }
    table
}

/// `eq(outputs, g)`-folded rows of a dense layer, by input position:
/// `F[pos(j)] = ∑_g eq(outputs, g)·M[g, j]`, a table of `2^bits` entries.
pub fn fold_rows(hq: &Hq, model: &Model, layer: usize, eq_outputs: &[H]) -> Vec<H> {
    let positions = input_positions(model, layer);
    let len = 1usize << input_bits(model, layer);
    let rows = &model.layers[layer].rows;
    let out_pos = &model.layers[layer].out_pos;
    let chunk = rows.len().div_ceil(rayon::current_num_threads().max(1)).max(1);
    rows.par_chunks(chunk)
        .enumerate()
        .map(|(index, block)| {
            let mut table = vec![H::ZERO; len];
            for (offset, row) in block.iter().enumerate() {
                let weight = &eq_outputs[out_pos[index * chunk + offset] as usize];
                for &(feature, value) in row {
                    let slot = &mut table[positions[feature as usize] as usize];
                    *slot = hq.add(slot, &hq.mul_small(weight, i64::from(value)));
                }
            }
            table
        })
        .reduce(
            || vec![H::ZERO; len],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(&b) {
                    *x = hq.add(x, y);
                }
                a
            },
        )
}

/// A claim evaluated on the model itself.
pub fn evaluate(hq: &Hq, model: &Model, claim: &WeightClaim) -> H {
    match claim.kind {
        ClaimKind::Dense { layer } => {
            let folded = fold_rows(hq, model, layer, &hq.eq_table(&claim.outputs));
            hq.mle(&folded, &claim.inputs)
        }
        ClaimKind::Conv => {
            let geometry = model.layers[0].conv.as_ref().expect("a convolution");
            let [gx, gy, zc, zt] = conv_factors(hq, geometry, &claim.outputs, &claim.inputs);
            let (f, channels) = (geometry.f, geometry.channels_in);
            let mut acc = H::ZERO;
            for t in 0..geometry.channels_out {
                for c in 0..channels {
                    let tc = hq.mul(&zt[t], &zc[c]);
                    let mut inner = H::ZERO;
                    for u in 0..f {
                        let mut row = H::ZERO;
                        for v in 0..f {
                            let weight = model.layers[0].weights[((t * channels + c) * f + u) * f + v];
                            row = hq.add(&row, &hq.mul_small(&gx[v], i64::from(weight)));
                        }
                        inner = hq.add(&inner, &hq.mul(&gy[u], &row));
                    }
                    acc = hq.add(&acc, &hq.mul(&tc, &inner));
                }
            }
            acc
        }
        ClaimKind::Bias { layer } => bias_mle(hq, model, layer, &claim.outputs),
    }
}

/// `b̃(point)` of a layer's bias.
pub fn bias_mle(hq: &Hq, model: &Model, layer: usize, point: &[H]) -> H {
    let eq = hq.eq_table(point);
    let data = &model.layers[layer];
    let mut acc = H::ZERO;
    for (g, &bias) in data.bias.iter().enumerate() {
        let term = hq.mul_scalar(&eq[data.out_pos[g] as usize], &hq.scalar_from_i128(bias));
        acc = hq.add(&acc, &term);
    }
    acc
}

/// The layout of the model owner's commitment.
#[derive(Clone, Debug)]
pub struct WeightLayout {
    /// `B`: the bits of an entry (a power of two, at most 16).
    pub entry_bits: usize,
    /// `m`: the index space of a column.
    pub index_bits: usize,
    /// Per layer: the first column of its matrix rows (`None` for the
    /// convolution).
    pub matrices: Vec<Option<usize>>,
    /// The column of the kernel.
    pub kernel: Option<usize>,
    /// Per layer: the first limb column of its bias, the limbs, and the bits
    /// of the offset bias.
    pub biases: Vec<(usize, usize, u32)>,
    pub used: usize,
    pub log_rows: usize,
    pub log_columns: usize,
}

impl WeightLayout {
    pub fn new(model: &Model) -> Self {
        let max_weight = model.layers.iter().map(|layer| layer.max_weight).max().unwrap_or(0);
        let mut entry_bits = 2usize;
        while 1i64 << (entry_bits - 1) <= i64::from(max_weight) {
            entry_bits *= 2;
        }
        assert!(entry_bits <= 16, "weights of at most 15 bits");
        let mut index_bits = 0;
        let (mut matrices, mut biases) = (Vec::new(), Vec::new());
        let (mut kernel, mut next) = (None, 0usize);
        for (i, layer) in model.layers.iter().enumerate() {
            match &layer.conv {
                Some(geometry) => {
                    index_bits = index_bits.max(geometry.kernel_bits());
                    kernel = Some(next);
                    matrices.push(None);
                    next += 1;
                }
                None => {
                    index_bits = index_bits.max(input_bits(model, i));
                    matrices.push(Some(next));
                    next += layer.n_out;
                }
            }
        }
        for layer in &model.layers {
            index_bits = index_bits.max(layer.out_bits);
            let largest = layer.bias.iter().map(|b| b.unsigned_abs()).max().unwrap_or(0);
            let bits = 128 - largest.leading_zeros() + 2;
            let limbs = (bits as usize).div_ceil(entry_bits);
            biases.push((next, limbs, bits));
            next += limbs;
        }
        let entry_log = entry_bits.trailing_zeros() as usize;
        // BitZ packs 128 bits per message symbol: at least 2^7 rows.
        index_bits = index_bits.max(7usize.saturating_sub(entry_log));
        let log_rows = index_bits + entry_log;
        let log_columns = ceil_log2(next).max(crate::layout::MIN_LOG_BITS.saturating_sub(log_rows));
        Self { entry_bits, index_bits, matrices, kernel, biases, used: next, log_rows, log_columns }
    }

    pub fn columns(&self) -> usize {
        1 << self.log_columns
    }

    pub fn opener(&self, target_bits: usize) -> Result<BitZOpener, String> {
        BitZOpener::new(
            IntegerMatrixLayout { row_vars: self.log_rows, col_vars: self.log_columns },
            BitZLigerito::Fast,
            target_bits,
        )
        .map_err(|error| format!("the weights opener: {error:?}"))
    }

    fn weight_offset(&self) -> i64 {
        1 << (self.entry_bits - 1)
    }

    /// The committed bits of a model.
    pub fn build(&self, model: &Model) -> Vec<Vec<u64>> {
        let (bits, words) = (self.entry_bits, (self.entry_bits << self.index_bits) / 64);
        let mask = (1u128 << bits) - 1;
        let offset = self.weight_offset();
        let set = |column: &mut [u64], x: usize, value: u64| {
            column[x * bits / 64] |= value << (x * bits % 64);
        };
        let mut columns = vec![vec![0u64; words]; self.columns()];
        for (i, layer) in model.layers.iter().enumerate() {
            match (&layer.conv, self.matrices[i]) {
                (Some(geometry), _) => {
                    let column = &mut columns[self.kernel.expect("a kernel column")];
                    for x in 0..1usize << geometry.kernel_bits() {
                        set(column, x, offset as u64);
                    }
                    let (f, channels) = (geometry.f, geometry.channels_in);
                    for (index, &weight) in layer.weights.iter().enumerate() {
                        let (t, c, u, v) = (index / (channels * f * f), index / (f * f) % channels, index / f % f, index % f);
                        let x = geometry.kernel_position(t, c, u, v);
                        column[x * bits / 64] &= !((mask as u64) << (x * bits % 64));
                        set(column, x, (i64::from(weight) + offset) as u64);
                    }
                }
                (None, Some(base)) => {
                    let positions = input_positions(model, i);
                    let space = 1usize << input_bits(model, i);
                    columns[base..base + layer.n_out].par_iter_mut().zip(layer.rows.par_iter()).for_each(
                        |(column, row)| {
                            let mut entries = vec![offset as u64; space];
                            for &(feature, weight) in row {
                                entries[positions[feature as usize] as usize] = (i64::from(weight) + offset) as u64;
                            }
                            for (x, &value) in entries.iter().enumerate() {
                                column[x * bits / 64] |= value << (x * bits % 64);
                            }
                        },
                    );
                }
                (None, None) => unreachable!("a dense layer has a block"),
            }
            let (base, limbs, bias_bits) = self.biases[i];
            let mut stored = vec![1u128 << (bias_bits - 1); 1 << layer.out_bits];
            for (g, &bias) in layer.bias.iter().enumerate() {
                stored[layer.out_pos[g] as usize] = (bias + (1i128 << (bias_bits - 1))) as u128;
            }
            for (x, &value) in stored.iter().enumerate() {
                for k in 0..limbs {
                    set(&mut columns[base + k], x, (value >> (k * bits) & mask) as u64);
                }
            }
        }
        columns
    }
}

/// A claim against the commitment: `⟨u ⊗ z, stored⟩ = value + correction`.
pub struct Functional {
    /// `u`: the weighted columns.
    pub columns: Vec<(usize, H)>,
    /// `z` as a tensor of factors over consecutive index fields, from the
    /// least significant; zero unless the remaining index bits are zero.
    pub factors: Vec<Vec<H>>,
    /// Which factors are `eq` tables of a point (they are evaluated as
    /// such), by the point.
    pub points: Vec<Option<Vec<H>>>,
    /// What the offsets of the stored entries add to the value.
    pub correction: H,
}

impl Functional {
    pub fn new(hq: &Hq, model: &Model, layout: &WeightLayout, claim: &WeightClaim) -> Self {
        let offset = hq.from_i64(layout.weight_offset());
        match claim.kind {
            ClaimKind::Dense { layer } => {
                let eq = hq.eq_table(&claim.outputs);
                let base = layout.matrices[layer].expect("a dense block");
                let data = &model.layers[layer];
                let columns: Vec<(usize, H)> =
                    (0..data.n_out).map(|g| (base + g, eq[data.out_pos[g] as usize])).collect();
                let total = columns.iter().fold(H::ZERO, |acc, (_, w)| hq.add(&acc, w));
                assert_eq!(claim.inputs.len(), input_bits(model, layer));
                Self {
                    columns,
                    factors: vec![hq.eq_table(&claim.inputs)],
                    points: vec![Some(claim.inputs.clone())],
                    correction: hq.mul(&offset, &total),
                }
            }
            ClaimKind::Conv => {
                let geometry = model.layers[0].conv.as_ref().expect("a convolution");
                let (to, ti) = (geometry.theta_out, geometry.theta_in);
                let [gx, gy, zc, zt] = conv_factors(hq, geometry, &claim.outputs, &claim.inputs);
                let correction = hq.mul(&offset, &hq.mul(&sum(hq, &gx), &sum(hq, &gy)));
                Self {
                    columns: vec![(layout.kernel.expect("a kernel column"), hq.one())],
                    factors: vec![gx, gy, zc, zt],
                    points: vec![
                        None,
                        None,
                        Some(claim.inputs[2 * ti..].to_vec()),
                        Some(claim.outputs[2 * to..].to_vec()),
                    ],
                    correction,
                }
            }
            ClaimKind::Bias { layer } => {
                let (base, limbs, bits) = layout.biases[layer];
                let columns = (0..limbs)
                    .map(|k| (base + k, hq.from_scalar(&hq.scalar_from_u128(1u128 << (k * layout.entry_bits)))))
                    .collect();
                assert_eq!(claim.outputs.len(), model.layers[layer].out_bits);
                Self {
                    columns,
                    factors: vec![hq.eq_table(&claim.outputs)],
                    points: vec![Some(claim.outputs.clone())],
                    correction: hq.from_scalar(&hq.scalar_from_u128(1u128 << (bits - 1))),
                }
            }
        }
    }

    /// `z` over the whole index space.
    pub fn row_table(&self, hq: &Hq, index_bits: usize) -> Vec<H> {
        let mut table = tensor(hq, &self.factors);
        table.resize(1 << index_bits, H::ZERO);
        table
    }

    /// The multilinear extension of `z` at `point`.
    pub fn row_value(&self, hq: &Hq, point: &[H]) -> H {
        let (mut acc, mut at) = (hq.one(), 0);
        for (factor, known) in self.factors.iter().zip(&self.points) {
            let bits = factor.len().trailing_zeros() as usize;
            let coordinates = &point[at..at + bits];
            let value = match known {
                Some(other) => hq.eq_points(other, coordinates),
                None => hq.mle(factor, coordinates),
            };
            acc = hq.mul(&acc, &value);
            at += bits;
        }
        let one = hq.one();
        for coordinate in &point[at..] {
            acc = hq.mul(&acc, &hq.sub(&one, coordinate));
        }
        acc
    }
}

/// `F(x) = ∑_c u[c]·stored[c][x]` of a claim, from the model.
fn stored_fold(hq: &Hq, model: &Model, layout: &WeightLayout, claim: &WeightClaim, functional: &Functional) -> Vec<H> {
    let len = 1usize << layout.index_bits;
    let offset = hq.from_i64(layout.weight_offset());
    let mut table = match claim.kind {
        ClaimKind::Dense { layer } => {
            let mut table = fold_rows(hq, model, layer, &hq.eq_table(&claim.outputs));
            let total = functional.columns.iter().fold(H::ZERO, |acc, (_, w)| hq.add(&acc, w));
            let constant = hq.mul(&offset, &total);
            for slot in table.iter_mut() {
                *slot = hq.add(slot, &constant);
            }
            table
        }
        ClaimKind::Conv => {
            let geometry = model.layers[0].conv.as_ref().expect("a convolution");
            let mut table = vec![offset; 1 << geometry.kernel_bits()];
            let (f, channels) = (geometry.f, geometry.channels_in);
            for (index, &weight) in model.layers[0].weights.iter().enumerate() {
                let (t, c, u, v) = (index / (channels * f * f), index / (f * f) % channels, index / f % f, index % f);
                table[geometry.kernel_position(t, c, u, v)] = hq.from_i64(i64::from(weight) + layout.weight_offset());
            }
            table
        }
        ClaimKind::Bias { layer } => {
            let (_, _, bits) = layout.biases[layer];
            let data = &model.layers[layer];
            let shift = 1i128 << (bits - 1);
            let mut table = vec![hq.from_scalar(&hq.scalar_from_i128(shift)); 1 << data.out_bits];
            for (g, &bias) in data.bias.iter().enumerate() {
                table[data.out_pos[g] as usize] = hq.from_scalar(&hq.scalar_from_i128(bias + shift));
            }
            table
        }
    };
    table.resize(len, H::ZERO);
    table
}

/// The opening of the model claims against the commitment.
#[derive(Clone, Debug)]
pub struct WeightsProof {
    pub rounds: Vec<[H; 2]>,
    /// `F_t(x*)`.
    pub folds: Vec<H>,
    pub opening: TensorOpening,
}

impl WeightsProof {
    pub fn size_bytes(&self, hq: &Hq) -> usize {
        (2 * self.rounds.len() + self.folds.len()) * hq.element_bytes() + self.opening.size_bytes()
    }
}

/// The column weights `∑_t γ^t·u_t` and the value `∑_t γ^t·F_t(x*)`.
fn combine(hq: &Hq, layout: &WeightLayout, functionals: &[Functional], folds: &[H], gamma: &H) -> (Vec<H>, H) {
    let mut weights = vec![H::ZERO; layout.columns()];
    let (mut value, mut power) = (H::ZERO, hq.one());
    for (functional, fold) in functionals.iter().zip(folds) {
        for (column, weight) in &functional.columns {
            weights[*column] = hq.add(&weights[*column], &hq.mul(&power, weight));
        }
        value = hq.add(&value, &hq.mul(&power, fold));
        power = hq.mul(&power, gamma);
    }
    (weights, value)
}

#[allow(clippy::too_many_arguments)]
pub fn prove<T: Transcript + Send>(
    hq: &Hq,
    crt: &Crt,
    model: &Model,
    layout: &WeightLayout,
    opener: &BitZOpener,
    hint: &FlockCommitHint,
    round0: ExternalProverRound0,
    transcript: &mut T,
    claims: &[WeightClaim],
) -> Result<WeightsProof, String> {
    let functionals: Vec<Functional> =
        claims.iter().map(|claim| Functional::new(hq, model, layout, claim)).collect();
    let beta = hq.sample(transcript);
    let mut power = hq.one();
    let mut pairs = Vec::with_capacity(claims.len());
    for (claim, functional) in claims.iter().zip(&functionals) {
        let fold = stored_fold(hq, model, layout, claim, functional);
        let mut row = functional.row_table(hq, layout.index_bits);
        for slot in row.iter_mut() {
            *slot = hq.mul(slot, &power);
        }
        pairs.push((fold, row));
        power = hq.mul(&power, &beta);
    }
    let (rounds, point, finals) = prove_products(hq, transcript, pairs);
    let folds: Vec<H> = finals.iter().map(|(fold, _)| *fold).collect();
    hq.absorb(transcript, &folds);
    let gamma = hq.sample(transcript);
    let (columns, _) = combine(hq, layout, &functionals, &folds, &gamma);
    let row_lift = lift_all(crt, &hq.eq_table(&point));
    let column_folds = fold_columns(hint.rows(), layout.entry_bits, &row_lift);
    let opening = prove_tensor(
        crt,
        opener,
        hint,
        round0,
        transcript,
        &row_lift,
        layout.entry_bits,
        &columns,
        &column_folds,
    )?;
    Ok(WeightsProof { rounds, folds, opening })
}

#[allow(clippy::too_many_arguments)]
pub fn verify<T: Transcript + Send>(
    hq: &Hq,
    crt: &Crt,
    shape: &Model,
    layout: &WeightLayout,
    opener: &BitZOpener,
    commitment: &Commitment,
    round0: ExternalVerifierRound0,
    transcript: &mut T,
    claims: &[WeightClaim],
    proof: &WeightsProof,
) -> Result<(), String> {
    let functionals: Vec<Functional> =
        claims.iter().map(|claim| Functional::new(hq, shape, layout, claim)).collect();
    if proof.folds.len() != claims.len() {
        return Err("the weights opening has the wrong number of folds".into());
    }
    let beta = hq.sample(transcript);
    let (mut claimed, mut power) = (H::ZERO, hq.one());
    let mut powers = Vec::with_capacity(claims.len());
    for (claim, functional) in claims.iter().zip(&functionals) {
        let stored = hq.add(&claim.value, &functional.correction);
        claimed = hq.add(&claimed, &hq.mul(&power, &stored));
        powers.push(power);
        power = hq.mul(&power, &beta);
    }
    let (last, point) = verify_rounds(hq, transcript, claimed, &proof.rounds, layout.index_bits)
        .ok_or("a malformed weights sumcheck")?;
    let mut expected = H::ZERO;
    for ((functional, fold), power) in functionals.iter().zip(&proof.folds).zip(&powers) {
        let row = hq.mul(power, &functional.row_value(hq, &point));
        expected = hq.add(&expected, &hq.mul(fold, &row));
    }
    if expected != last {
        return Err("the weights sumcheck does not end in the claimed folds".into());
    }
    hq.absorb(transcript, &proof.folds);
    let gamma = hq.sample(transcript);
    let (columns, value) = combine(hq, layout, &functionals, &proof.folds, &gamma);
    verify_tensor(
        hq,
        crt,
        opener,
        commitment,
        round0,
        transcript,
        &hq.eq_table(&point),
        layout.entry_bits,
        &columns,
        &value,
        &proof.opening,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ckks::Prng;
    use crate::hq::D;
    use crate::network::Net;
    use crate::params::{Rescale, Sizing, choose};
    use bitz::transcript::Blake3Transcript;

    fn random_point(hq: &Hq, rng: &mut Prng, len: usize) -> Vec<H> {
        (0..len)
            .map(|_| {
                let mut out = H::ZERO;
                for (u, m) in hq.moduli.iter().enumerate() {
                    for i in 0..D {
                        out.0[u][i] = rng.below(m.p);
                    }
                }
                out
            })
            .collect()
    }

    /// The closed form of the convolution is the multilinear extension of
    /// its unrolled matrix, and the committed model opens to every kind of
    /// claim; a wrong value is rejected.
    #[test]
    fn model_claims_open_against_the_commitment() {
        let net = Net::synthetic_conv("c", 2, 6, 3, 3, 2, 1, &[5, 3], 3, 4, 7);
        let scales = net.layers.iter().map(|layer| layer.scale).collect();
        let mut sizing = Sizing::new(scales, net.maxima(4), 26.0, vec![17.0]);
        sizing.n = 256;
        sizing.rescale = Rescale::Standard;
        let params = choose(&sizing).unwrap();
        let model = Model::new(&net, &params);
        let (hq, crt) = (Hq::new(&params.primes), Crt::new(&params.primes));
        let mut rng = Prng::new(4, "weights");
        let geometry = model.layers[0].conv.clone().unwrap();

        // The closed form against the unrolled matrix.
        let outputs = random_point(&hq, &mut rng, model.layers[0].out_bits);
        let inputs = random_point(&hq, &mut rng, model.in_bits);
        let conv = WeightClaim { kind: ClaimKind::Conv, outputs: outputs.clone(), inputs: inputs.clone(), value: H::ZERO };
        let unrolled = hq.mle(&fold_rows(&hq, &model, 0, &hq.eq_table(&outputs)), &inputs);
        assert_eq!(evaluate(&hq, &model, &conv), unrolled);
        assert!(geometry.kernel_bits() > 0);

        let mut claims = vec![conv];
        for layer in 1..3 {
            claims.push(WeightClaim {
                kind: ClaimKind::Dense { layer },
                outputs: random_point(&hq, &mut rng, model.layers[layer].out_bits),
                inputs: random_point(&hq, &mut rng, model.layers[layer - 1].out_bits),
                value: H::ZERO,
            });
        }
        for layer in 0..3 {
            claims.push(WeightClaim {
                kind: ClaimKind::Bias { layer },
                outputs: random_point(&hq, &mut rng, model.layers[layer].out_bits),
                inputs: Vec::new(),
                value: H::ZERO,
            });
        }
        for claim in claims.iter_mut() {
            claim.value = evaluate(&hq, &model, claim);
        }

        let layout = WeightLayout::new(&model);
        let opener = layout.opener(100).unwrap();
        let hint = opener.commit(layout.build(&model)).unwrap();
        let mut prover = Blake3Transcript::new();
        let round0 = opener.bind_external_prover(&mut prover, &hint).unwrap();
        let proof = prove(&hq, &crt, &model, &layout, &opener, &hint, round0, &mut prover, &claims).unwrap();

        let check = |claims: &[WeightClaim]| {
            let mut verifier = Blake3Transcript::new();
            let round0 = opener
                .bind_external_verifier(&mut verifier, &hint.commitment, &proof.opening.proof)
                .map_err(|error| format!("{error:?}"))?;
            verify(&hq, &crt, &model, &layout, &opener, &hint.commitment, round0, &mut verifier, claims, &proof)
        };
        check(&claims).unwrap();
        for t in 0..claims.len() {
            let mut wrong = claims.clone();
            wrong[t].value = hq.add(&wrong[t].value, &hq.one());
            assert!(check(&wrong).is_err(), "claim {t}");
        }
    }
}
