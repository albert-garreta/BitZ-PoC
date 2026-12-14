//! The encrypted evaluation of a square-activation network and its trace.
//!
//! One ciphertext per feature, the batch in its slots. With `L + 1` layers
//! there are `L` levels; level `l` holds, for the scheme's level set `S_l`:
//!
//! * `lc_l[j] = (x0, x1)`: the input of the squares. `lc_0 = M_0·c_in + b_0`
//!   (a linear layer on the fresh ciphertexts); `lc_{l+1}` is the rescaled
//!   output of level `l`.
//! * `pm_l[j] = (x0², 2·x0·x1, x1²)` and `l3_l[g] = ∑_j M_{l+1}[g, j]·pm_l[j]`
//!   (three components).
//! * At the last level the outputs `c_out[g] = l3[g] + (b_L[g], 0, 0)`: not
//!   relinearized, not rescaled.
//! * Below it, a key switch with one balanced digit per prime of `S_l`,
//!   `w_i ≡ l3[g][2] (mod p_i)`, `c_b = l3[g][b] + ∑_i evk_b[i]·w_i +
//!   [b = 0]·b_{l+1}[g]`, and a rescale with the centered remainder `r_b` of
//!   `P_l·c_b` modulo `q_drop_l`: `V_b = rsc_l·(P_l·c_b − r_b)` modulo
//!   `q_{l+1}`.
//!
//! The digits, the remainders and the rescaled values `V` are the witness of
//! the proof ([`crate::layout`]); everything else is a function of them, of
//! the inputs and of the model.

use rayon::prelude::*;

use crate::ckks::{Crt, Ring, Scheme, bytes_of};
use crate::network::{Kind, Net};
use crate::params::Params;

/// `⌈log₂ x⌉`, zero for `x ≤ 1`.
pub fn ceil_log2(x: usize) -> usize {
    if x <= 1 { 0 } else { (usize::BITS - (x - 1).leading_zeros()) as usize }
}

/// Ring elements in residue form, `[gate][component][prime of set][N]`.
#[derive(Clone, Debug)]
pub struct Wires {
    pub gates: usize,
    pub comps: usize,
    /// The primes the residues are held at.
    pub set: Vec<usize>,
    pub n: usize,
    pub data: Vec<u64>,
}

impl Wires {
    pub fn zeros(gates: usize, comps: usize, set: &[usize], n: usize) -> Self {
        Self { gates, comps, set: set.to_vec(), n, data: vec![0; gates * comps * set.len() * n] }
    }

    /// The length of one gate.
    pub fn stride(&self) -> usize {
        self.comps * self.set.len() * self.n
    }

    pub fn poly(&self, gate: usize, comp: usize, k: usize) -> &[u64] {
        let start = ((gate * self.comps + comp) * self.set.len() + k) * self.n;
        &self.data[start..start + self.n]
    }

    pub fn gate(&self, gate: usize) -> &[u64] {
        let stride = self.stride();
        &self.data[gate * stride..(gate + 1) * stride]
    }

    pub fn digest(&self, domain: &str) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key(domain);
        hasher.update(&(self.gates as u64).to_le_bytes());
        hasher.update(&(self.comps as u64).to_le_bytes());
        hasher.update(&(self.set.len() as u64).to_le_bytes());
        hasher.update_rayon(bytes_of(&self.data));
        *hasher.finalize().as_bytes()
    }
}

/// The index layout of a convolution: an output `(t, y, x)` sits at position
/// `(t·2^θo + y)·2^θo + x`, an input pixel `(c, y, x)` at `(c·2^θi + y +
/// pad)·2^θi + x + pad`, and a kernel entry `(t, c, u, v)` at `((t·2^γc +
/// c)·2^γf + u)·2^γf + v`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvGeometry {
    pub channels_out: usize,
    pub channels_in: usize,
    pub f: usize,
    pub h: usize,
    pub stride: usize,
    pub pad: usize,
    /// The side of the output map.
    pub m: usize,
    pub theta_in: usize,
    pub theta_out: usize,
    pub gamma_c: usize,
    pub gamma_t: usize,
    pub gamma_f: usize,
}

impl ConvGeometry {
    pub fn kernel_bits(&self) -> usize {
        self.gamma_t + self.gamma_c + 2 * self.gamma_f
    }

    pub fn kernel_position(&self, t: usize, c: usize, u: usize, v: usize) -> usize {
        ((((t << self.gamma_c) | c) << self.gamma_f | u) << self.gamma_f) | v
    }
}

/// One layer of the integer model.
#[derive(Clone, Debug)]
pub struct ModelLayer {
    /// By output feature: the nonzero `(input feature, weight)` pairs.
    pub rows: Vec<Vec<(u32, i32)>>,
    /// The bias of each output feature at the layer's scale.
    pub bias: Vec<i128>,
    pub n_in: usize,
    pub n_out: usize,
    /// The output index space has `2^out_bits` positions; feature `g` sits
    /// at `out_pos[g]`.
    pub out_bits: usize,
    pub out_pos: Vec<u32>,
    pub conv: Option<ConvGeometry>,
    /// The weights as given: `(n_out, n_in)` row-major for a dense layer,
    /// `K[t][c][u][v]` for a convolution.
    pub weights: Vec<i32>,
    pub max_weight: i32,
}

/// The integer model the proof is about: the weights, the biases rounded at
/// the scales of a parameter set, and the index spaces.
#[derive(Clone, Debug)]
pub struct Model {
    pub layers: Vec<ModelLayer>,
    pub in_bits: usize,
    pub in_pos: Vec<u32>,
}

impl Model {
    pub fn new(net: &Net, params: &Params) -> Self {
        assert_eq!(net.layers.len(), params.num_levels() + 1);
        let mut layers = Vec::new();
        let (mut in_bits, mut in_pos) = (0, Vec::new());
        for (i, layer) in net.layers.iter().enumerate() {
            let log_scale = if i == 0 {
                params.delta_in - layer.scale.log2()
            } else {
                params.pres[i - 1]
            };
            let factor = 2f64.powf(log_scale);
            let bias: Vec<i128> = layer.bias.iter().map(|b| (b * factor).round() as i128).collect();
            let (out_bits, out_pos, conv) = match layer.kind {
                Kind::Dense => {
                    if i == 0 {
                        in_bits = ceil_log2(layer.n_in);
                        in_pos = (0..layer.n_in as u32).collect();
                    }
                    (ceil_log2(layer.n_out), (0..layer.n_out as u32).collect(), None)
                }
                Kind::Conv { channels_out, channels_in, f, h, w, stride, pad } => {
                    assert_eq!(i, 0, "a convolution is supported as the first layer");
                    assert_eq!(h, w);
                    let m = layer.out_side();
                    let geometry = ConvGeometry {
                        channels_out,
                        channels_in,
                        f,
                        h,
                        stride,
                        pad,
                        m,
                        theta_in: ceil_log2(h + pad),
                        theta_out: ceil_log2(m),
                        gamma_c: ceil_log2(channels_in),
                        gamma_t: ceil_log2(channels_out),
                        gamma_f: ceil_log2(f),
                    };
                    let (ti, to) = (geometry.theta_in, geometry.theta_out);
                    in_bits = geometry.gamma_c + 2 * ti;
                    in_pos = (0..layer.n_in)
                        .map(|index| {
                            let (c, y, x) = (index / (h * w), index / w % h, index % w);
                            ((((c << ti) | (y + pad)) << ti) | (x + pad)) as u32
                        })
                        .collect();
                    let out_pos = (0..layer.n_out)
                        .map(|index| {
                            let (t, y, x) = (index / (m * m), index / m % m, index % m);
                            ((((t << to) | y) << to) | x) as u32
                        })
                        .collect();
                    (geometry.gamma_t + 2 * to, out_pos, Some(geometry))
                }
            };
            let max_weight = layer.weights.iter().map(|w| w.abs()).max().unwrap_or(0);
            layers.push(ModelLayer {
                rows: layer.sparse_rows(),
                bias,
                n_in: layer.n_in,
                n_out: layer.n_out,
                out_bits,
                out_pos,
                conv,
                weights: layer.weights.clone(),
                max_weight,
            });
        }
        Self { layers, in_bits, in_pos }
    }

    pub fn num_levels(&self) -> usize {
        self.layers.len() - 1
    }

    /// The architecture and the index spaces without the weights: what a
    /// verifier of a committed model holds.
    pub fn shape_only(&self) -> Self {
        let layers = self
            .layers
            .iter()
            .map(|layer| ModelLayer {
                rows: Vec::new(),
                bias: Vec::new(),
                weights: Vec::new(),
                max_weight: 0,
                ..layer.clone()
            })
            .collect();
        Self { layers, in_bits: self.in_bits, in_pos: self.in_pos.clone() }
    }

    /// The index space of the squares of level `l`: the outputs of layer `l`.
    pub fn level_bits(&self, level: usize) -> usize {
        self.layers[level].out_bits
    }

    /// A digest of the architecture and of the integer model.
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key("vcryptonets/model/v1");
        hasher.update(&(self.layers.len() as u64).to_le_bytes());
        for layer in &self.layers {
            for value in [layer.n_in, layer.n_out, layer.out_bits] {
                hasher.update(&(value as u64).to_le_bytes());
            }
            hasher.update(format!("{:?}", layer.conv).as_bytes());
            for weight in &layer.weights {
                hasher.update(&weight.to_le_bytes());
            }
            for bias in &layer.bias {
                hasher.update(&bias.to_le_bytes());
            }
        }
        *hasher.finalize().as_bytes()
    }

    /// A digest of the architecture alone (what a statement with committed
    /// weights binds).
    pub fn shape_digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_derive_key("vcryptonets/model-shape/v1");
        hasher.update(&(self.layers.len() as u64).to_le_bytes());
        for layer in &self.layers {
            for value in [layer.n_in, layer.n_out, layer.out_bits] {
                hasher.update(&(value as u64).to_le_bytes());
            }
            hasher.update(format!("{:?}", layer.conv).as_bytes());
        }
        *hasher.finalize().as_bytes()
    }
}

/// Everything the evaluation produces.
#[derive(Clone, Debug)]
pub struct Trace {
    /// The fresh ciphertexts, one per input feature.
    pub inputs: Wires,
    /// `lc_l`, by feature of layer `l`.
    pub lc: Vec<Wires>,
    /// Per key-switching level: the digits `[g][i ∈ S_l][N]`.
    pub digits: Vec<Vec<i64>>,
    /// Per key-switching level: the remainders `[g][b][N]`.
    pub rems: Vec<Vec<i128>>,
    /// Per key-switching level: the rescaled values in `[0, q_{l+1})`,
    /// `[g][b][N]`.
    pub vals: Vec<Vec<u128>>,
    /// The output ciphertexts (three components).
    pub outputs: Wires,
}

/// Encrypts a batch: slot `k` of feature `i` holds input `batch[k]`.
pub fn encrypt_batch(scheme: &Scheme, net: &Net, batch: &[usize]) -> Wires {
    let params = &scheme.params;
    let (n, set) = (params.n, params.levels[0].clone());
    assert!(batch.len() <= n / 2);
    let features = net.n_in();
    let mut wires = Wires::zeros(features, 2, &set, n);
    let stride = wires.stride();
    let width = set.len() * n;
    wires.data.par_chunks_mut(stride).enumerate().for_each(|(i, dst)| {
        let values: Vec<f64> =
            batch.iter().map(|&k| f64::from(net.x_test[k * features + i]) / 255.0).collect();
        let coeffs = scheme.encoder.encode(&values, params.delta_in);
        let ct = scheme.encrypt_at(&coeffs, i as u64);
        let full = scheme.ring.len();
        for comp in 0..2 {
            for (k, &u) in set.iter().enumerate() {
                dst[comp * width + k * n..comp * width + (k + 1) * n]
                    .copy_from_slice(&ct[comp * full + u * n..comp * full + (u + 1) * n]);
            }
        }
    });
    wires
}

/// `∑ weight · input[feature]` for every row, component by component, in
/// whatever form (coefficients or transform values) the input is.
fn linear(ring: &Ring, rows: &[Vec<(u32, i32)>], input: &Wires) -> Wires {
    let mut out = Wires::zeros(rows.len(), input.comps, &input.set, input.n);
    let (n, stride, polys) = (input.n, out.stride(), input.comps * input.set.len());
    out.data.par_chunks_mut(stride).zip(rows.par_iter()).for_each(|(dst, row)| {
        let (mut plus, mut minus) = (vec![0u64; n], vec![0u64; n]);
        for poly in 0..polys {
            let modulus = ring.modulus(input.set[poly % input.set.len()]);
            // Unreduced sums of `mass` residues stay below 2^64.
            let limit = (1u64 << (64 - modulus.bits())) - 1;
            plus.fill(0);
            minus.fill(0);
            let (mut mass_plus, mut mass_minus) = (0u64, 0u64);
            for &(feature, weight) in row {
                let src = &input.data[feature as usize * stride + poly * n..][..n];
                let size = u64::from(weight.unsigned_abs());
                assert!(size <= limit, "a weight too large for lazy accumulation");
                let (acc, mass) =
                    if weight > 0 { (&mut plus, &mut mass_plus) } else { (&mut minus, &mut mass_minus) };
                if *mass + size > limit {
                    for value in acc.iter_mut() {
                        *value = modulus.reduce(*value);
                    }
                    *mass = 1;
                }
                *mass += size;
                if size == 1 {
                    for (a, &x) in acc.iter_mut().zip(src) {
                        *a += x;
                    }
                } else {
                    for (a, &x) in acc.iter_mut().zip(src) {
                        *a += size * x;
                    }
                }
            }
            for ((slot, &p), &m) in dst[poly * n..(poly + 1) * n].iter_mut().zip(&plus).zip(&minus) {
                *slot = modulus.sub(modulus.reduce(p), modulus.reduce(m));
            }
        }
    });
    out
}

/// The squares of a level in transform form: `(x0², 2·x0·x1, x1²)`.
fn premult(ring: &Ring, lc: &Wires) -> Wires {
    let mut out = Wires::zeros(lc.gates, 3, &lc.set, lc.n);
    let (n, width) = (lc.n, lc.set.len());
    let stride = out.stride();
    out.data.par_chunks_mut(stride).enumerate().for_each(|(g, dst)| {
        for (k, &u) in lc.set.iter().enumerate() {
            let ntt = &ring.ntts[u];
            let modulus = &ntt.modulus;
            let mut a = lc.poly(g, 0, k).to_vec();
            let mut b = lc.poly(g, 1, k).to_vec();
            ntt.forward(&mut a);
            ntt.forward(&mut b);
            for j in 0..n {
                let cross = modulus.mul(a[j], b[j]);
                dst[k * n + j] = modulus.mul(a[j], a[j]);
                dst[(width + k) * n + j] = modulus.add(cross, cross);
                dst[(2 * width + k) * n + j] = modulus.mul(b[j], b[j]);
            }
        }
    });
    out
}

/// Evaluates the network on encrypted inputs and records the trace.
pub fn evaluate(scheme: &Scheme, model: &Model, inputs: Wires) -> Trace {
    let params = &scheme.params;
    let ring = &scheme.ring;
    let n = params.n;
    let levels = params.num_levels();
    assert_eq!(model.num_levels(), levels);
    let moduli = params.moduli();

    // Layer 0 on the fresh ciphertexts, plus its bias.
    let mut lc0 = linear(ring, &model.layers[0].rows, &inputs);
    let stride = lc0.stride();
    let set0 = lc0.set.clone();
    lc0.data.par_chunks_mut(stride).zip(model.layers[0].bias.par_iter()).for_each(|(dst, &bias)| {
        for (k, &u) in set0.iter().enumerate() {
            dst[k * n] = moduli[u].add(dst[k * n], moduli[u].reduce_i128(bias));
        }
    });

    let mut lc = vec![lc0];
    let (mut digits, mut rems, mut vals) = (Vec::new(), Vec::new(), Vec::new());
    let mut outputs = None;
    for level in 0..levels {
        let set = params.levels[level].clone();
        let width = set.len();
        let squares = premult(ring, &lc[level]);
        let l3 = linear(ring, &model.layers[level + 1].rows, &squares);
        drop(squares);
        let gates = l3.gates;
        let bias = &model.layers[level + 1].bias;
        if level == levels - 1 {
            let mut out = Wires::zeros(gates, 3, &set, n);
            let stride = out.stride();
            out.data.par_chunks_mut(stride).enumerate().for_each(|(g, dst)| {
                dst.copy_from_slice(l3.gate(g));
                for comp in 0..3 {
                    for (k, &u) in set.iter().enumerate() {
                        ring.ntts[u].inverse(&mut dst[(comp * width + k) * n..][..n]);
                    }
                }
                for (k, &u) in set.iter().enumerate() {
                    dst[k * n] = moduli[u].add(dst[k * n], moduli[u].reduce_i128(bias[g]));
                }
            });
            outputs = Some(out);
            break;
        }

        // The evaluation key in transform form: [b][i][k].
        let key = &scheme.public.evk[level];
        let key_ntt: Vec<Vec<Vec<Vec<u64>>>> = (0..2)
            .map(|b| {
                (0..width)
                    .map(|i| {
                        set.iter()
                            .map(|&u| {
                                let mut poly = key.key[b][i][u * n..(u + 1) * n].to_vec();
                                ring.ntts[u].forward(&mut poly);
                                poly
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let next = params.levels[level + 1].clone();
        let dropped = params.dropped(level);
        let crt_drop = Crt::new(&dropped.iter().map(|&u| params.primes[u]).collect::<Vec<_>>());
        let crt_next = Crt::new(&next.iter().map(|&u| params.primes[u]).collect::<Vec<_>>());
        let (p_mul, rsc) = (params.p_mul(level), params.rsc(level));

        let mut level_digits = vec![0i64; gates * width * n];
        let mut level_rems = vec![0i128; gates * 2 * n];
        let mut level_vals = vec![0u128; gates * 2 * n];
        let mut rescaled = Wires::zeros(gates, 2, &next, n);
        let out_stride = rescaled.stride();
        level_digits
            .par_chunks_mut(width * n)
            .zip(level_rems.par_chunks_mut(2 * n))
            .zip(level_vals.par_chunks_mut(2 * n))
            .zip(rescaled.data.par_chunks_mut(out_stride))
            .enumerate()
            .for_each(|(g, (((digit_dst, rem_dst), val_dst), lc_dst))| {
                // The digits: the centered residues of the third component.
                let mut d2: Vec<Vec<u64>> = Vec::with_capacity(width);
                for (i, &u) in set.iter().enumerate() {
                    let mut poly = l3.poly(g, 2, i).to_vec();
                    ring.ntts[u].inverse(&mut poly);
                    let p = moduli[u].p;
                    for (slot, &x) in digit_dst[i * n..(i + 1) * n].iter_mut().zip(&poly) {
                        *slot = if x > p / 2 { x as i64 - p as i64 } else { x as i64 };
                    }
                    d2.push(poly);
                }
                // c_b = l3[b] + ∑_i evk_b[i]·w_i (+ the bias), prime by prime.
                let mut c = vec![vec![0u64; width * n]; 2];
                for (k, &u) in set.iter().enumerate() {
                    let ntt = &ring.ntts[u];
                    let modulus = &ntt.modulus;
                    let mut acc0 = l3.poly(g, 0, k).to_vec();
                    let mut acc1 = l3.poly(g, 1, k).to_vec();
                    for i in 0..width {
                        let transformed: Vec<u64>;
                        let digit: &[u64] = if i == k {
                            l3.poly(g, 2, k)
                        } else {
                            let mut poly: Vec<u64> = digit_dst[i * n..(i + 1) * n]
                                .iter()
                                .map(|&w| modulus.reduce_i64(w))
                                .collect();
                            ntt.forward(&mut poly);
                            transformed = poly;
                            &transformed
                        };
                        for j in 0..n {
                            acc0[j] = modulus.add(acc0[j], modulus.mul(key_ntt[0][i][k][j], digit[j]));
                            acc1[j] = modulus.add(acc1[j], modulus.mul(key_ntt[1][i][k][j], digit[j]));
                        }
                    }
                    ntt.inverse(&mut acc0);
                    ntt.inverse(&mut acc1);
                    acc0[0] = modulus.add(acc0[0], modulus.reduce_i128(bias[g]));
                    c[0][k * n..(k + 1) * n].copy_from_slice(&acc0);
                    c[1][k * n..(k + 1) * n].copy_from_slice(&acc1);
                }
                // The rescale.
                let mut residues = vec![0u64; dropped.len()];
                let mut out = vec![0u64; next.len()];
                for b in 0..2 {
                    for j in 0..n {
                        for (slot, &u) in residues.iter_mut().zip(&dropped) {
                            let k = set.iter().position(|&x| x == u).expect("a dropped prime");
                            *slot = moduli[u].mul(p_mul[u], c[b][k * n + j]);
                        }
                        let r = crt_drop.lift_centered(&residues);
                        rem_dst[b * n + j] = r;
                        for (t, &u) in next.iter().enumerate() {
                            let modulus = &moduli[u];
                            let scaled = match set.iter().position(|&x| x == u) {
                                Some(k) => modulus.mul(p_mul[u], c[b][k * n + j]),
                                None => 0,
                            };
                            out[t] = modulus.mul(rsc[u], modulus.sub(scaled, modulus.reduce_i128(r)));
                            lc_dst[(b * next.len() + t) * n + j] = out[t];
                        }
                        val_dst[b * n + j] = crt_next.lift(&out);
                    }
                }
                drop(d2);
            });
        digits.push(level_digits);
        rems.push(level_rems);
        vals.push(level_vals);
        lc.push(rescaled);
    }
    Trace { inputs, lc, digits, rems, vals, outputs: outputs.expect("a last level") }
}

/// Decrypts the outputs: `[output feature][slot]`, for the first `count`
/// slots.
pub fn decrypt_outputs(scheme: &Scheme, trace: &Trace, count: usize) -> Vec<Vec<f64>> {
    let params = &scheme.params;
    let level = params.num_levels() - 1;
    let (n, full) = (params.n, scheme.ring.len());
    let out = &trace.outputs;
    (0..out.gates)
        .map(|g| {
            let mut ct = vec![0u64; 3 * full];
            for comp in 0..3 {
                for (k, &u) in out.set.iter().enumerate() {
                    ct[comp * full + u * n..comp * full + (u + 1) * n].copy_from_slice(out.poly(g, comp, k));
                }
            }
            let message = scheme.decrypt(&ct, level);
            scheme.encoder.decode(&message, params.pres[level], count)
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::params::{Rescale, Sizing, choose};

    /// A small network with its parameters, keys and one evaluated batch.
    pub(crate) fn small_instance(
        net: Net,
        n: usize,
        delta_in: f64,
        deltas: Vec<f64>,
        min_bits: f64,
        rescale: Rescale,
        batch: usize,
        sigma: f64,
    ) -> (Net, Scheme, Model, Trace) {
        let scales = net.layers.iter().map(|layer| layer.scale).collect();
        let mut sizing = Sizing::new(scales, net.maxima(net.samples()), delta_in, deltas);
        sizing.n = n;
        sizing.min_bits = min_bits;
        sizing.rescale = rescale;
        let mut params = choose(&sizing).unwrap();
        params.sigma = sigma;
        let scheme = Scheme::keygen(params, 5);
        let model = Model::new(&net, &scheme.params);
        let batch: Vec<usize> = (0..batch).collect();
        let inputs = encrypt_batch(&scheme, &net, &batch);
        let trace = evaluate(&scheme, &model, inputs);
        (net, scheme, model, trace)
    }

    fn check_outputs(net: &Net, scheme: &Scheme, trace: &Trace, batch: usize, tolerance: f64) {
        let decrypted = decrypt_outputs(scheme, trace, batch);
        for k in 0..batch {
            let expected = net.forward(&net.input(k));
            let expected = expected.last().unwrap();
            for (g, value) in expected.iter().enumerate() {
                let got = decrypted[g][k];
                assert!((got - value).abs() < tolerance, "sample {k} output {g}: {got} vs {value}");
            }
        }
    }

    #[test]
    fn two_levels_decrypt_to_the_plaintext_network() {
        for rescale in [Rescale::Standard, Rescale::Rational] {
            let net = Net::synthetic("t", &[6, 5, 4, 3], 3, 8, 1);
            // Three layers of the four: a two-level circuit.
            let net = Net { layers: net.layers[..3].to_vec(), ..net };
            let (delta_in, deltas, min_bits) = match rescale {
                Rescale::Standard => (26.0, vec![17.0], 40.0),
                Rescale::Rational => (22.0, vec![16.0], 33.0),
            };
            let (net, scheme, _, trace) =
                small_instance(net, 256, delta_in, deltas, min_bits, rescale, 8, 3.2);
            assert_eq!(trace.lc.len(), 2);
            assert_eq!(trace.digits.len(), 1);
            check_outputs(&net, &scheme, &trace, 8, 2e-2);
        }
    }

    #[test]
    fn three_levels_and_a_convolution_decrypt() {
        let net = Net::synthetic_conv("c", 1, 6, 2, 3, 2, 1, &[5, 4, 3], 2, 6, 7);
        // The key-switching error of the RNS gadget is of the order of
        // `σ·N·p_max`, which three levels below 126 bits cannot absorb: the
        // evaluator's logic is checked here with error-free keys.
        let (net, scheme, model, trace) =
            small_instance(net, 256, 25.0, vec![25.0, 19.0], 33.0, Rescale::Standard, 6, 0.0);
        assert_eq!(trace.lc.len(), 3);
        assert_eq!(trace.digits.len(), 2);
        assert!(model.layers[0].conv.is_some());
        check_outputs(&net, &scheme, &trace, 6, 5e-2);
    }
}
