//! Square-activation networks in circuit form, as in the Verifiable
//! CryptoNets artifact: `z_0 = s_0 K_0 x + b_0`, `z_i = s_i K_i z_{i−1}² +
//! b_i`, with integer weights `K_i` (a convolution keeps its kernels), one
//! real scale `s_i` per layer and a real bias per output feature. Features of
//! a convolution are in `(channel, y, x)` order.
//!
//! [`Net::load`] reads a model and its test set from directories of `.npy`
//! files: the artifact's `models/NAME.npz` and `data/DATASET.npz` archives,
//! each unpacked into a directory of its own.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Dense,
    /// `K` is `(C_out, C_in, f, f)`; the input is `(C_in, H, W)`.
    Conv {
        channels_out: usize,
        channels_in: usize,
        f: usize,
        h: usize,
        w: usize,
        stride: usize,
        pad: usize,
    },
}

#[derive(Clone, Debug)]
pub struct Layer {
    pub kind: Kind,
    /// Dense: `(n_out, n_in)` row-major. Convolution: `K[t][c][u][v]`.
    pub weights: Vec<i32>,
    pub scale: f64,
    pub bias: Vec<f64>,
    pub n_in: usize,
    pub n_out: usize,
}

impl Layer {
    pub fn dense(weights: Vec<i32>, n_out: usize, n_in: usize, scale: f64, bias: Vec<f64>) -> Self {
        assert_eq!(weights.len(), n_out * n_in);
        assert_eq!(bias.len(), n_out);
        Self { kind: Kind::Dense, weights, scale, bias, n_in, n_out }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn conv(
        weights: Vec<i32>,
        channels_out: usize,
        channels_in: usize,
        f: usize,
        h: usize,
        w: usize,
        stride: usize,
        pad: usize,
        scale: f64,
        bias: Vec<f64>,
    ) -> Self {
        assert_eq!(h, w, "square inputs");
        assert_eq!(weights.len(), channels_out * channels_in * f * f);
        let m = (h + 2 * pad - f) / stride + 1;
        let n_out = channels_out * m * m;
        assert_eq!(bias.len(), n_out);
        Self {
            kind: Kind::Conv { channels_out, channels_in, f, h, w, stride, pad },
            weights,
            scale,
            bias,
            n_in: channels_in * h * w,
            n_out,
        }
    }

    /// The side of a convolution's output map.
    pub fn out_side(&self) -> usize {
        match self.kind {
            Kind::Conv { f, h, stride, pad, .. } => (h + 2 * pad - f) / stride + 1,
            Kind::Dense => 0,
        }
    }

    /// The integer matrix of the layer by rows: for each output, its nonzero
    /// `(input, weight)` pairs in increasing input order (a convolution
    /// unrolled, zero padding).
    pub fn sparse_rows(&self) -> Vec<Vec<(u32, i32)>> {
        match self.kind {
            Kind::Dense => (0..self.n_out)
                .map(|g| {
                    self.weights[g * self.n_in..(g + 1) * self.n_in]
                        .iter()
                        .enumerate()
                        .filter(|(_, w)| **w != 0)
                        .map(|(j, &w)| (j as u32, w))
                        .collect()
                })
                .collect(),
            Kind::Conv { channels_out, channels_in, f, h, w, stride, pad } => {
                let m = self.out_side();
                let mut rows = Vec::with_capacity(self.n_out);
                for t in 0..channels_out {
                    for i in 0..m {
                        for j in 0..m {
                            let mut row = Vec::new();
                            for c in 0..channels_in {
                                for u in 0..f {
                                    for v in 0..f {
                                        let (y, x) = (stride * i + u, stride * j + v);
                                        if y < pad || x < pad || y - pad >= h || x - pad >= w {
                                            continue;
                                        }
                                        let weight = self.weights[((t * channels_in + c) * f + u) * f + v];
                                        if weight != 0 {
                                            row.push((((c * h + y - pad) * w + x - pad) as u32, weight));
                                        }
                                    }
                                }
                            }
                            row.sort_unstable_by_key(|entry| entry.0);
                            rows.push(row);
                        }
                    }
                }
                rows
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Net {
    pub name: String,
    pub layers: Vec<Layer>,
    /// Test inputs, `F_0` bytes each (the input is `x / 255`).
    pub x_test: Vec<u8>,
    pub y_test: Vec<u8>,
}

impl Net {
    pub fn n_in(&self) -> usize {
        self.layers[0].n_in
    }

    pub fn samples(&self) -> usize {
        self.y_test.len()
    }

    /// Input `k` of the test set as reals in `[0, 1]`.
    pub fn input(&self, k: usize) -> Vec<f64> {
        let f = self.n_in();
        self.x_test[k * f..(k + 1) * f].iter().map(|&b| f64::from(b) / 255.0).collect()
    }

    /// The plaintext circuit on one input: `[z_0, …, z_L]`.
    pub fn forward(&self, x: &[f64]) -> Vec<Vec<f64>> {
        let mut out: Vec<Vec<f64>> = Vec::with_capacity(self.layers.len());
        for (i, layer) in self.layers.iter().enumerate() {
            let input: Vec<f64> = if i == 0 { x.to_vec() } else { out[i - 1].iter().map(|z| z * z).collect() };
            let rows = self.rows(i);
            let z = rows
                .iter()
                .zip(&layer.bias)
                .map(|(row, bias)| {
                    let sum: f64 = row.iter().map(|&(j, w)| f64::from(w) * input[j as usize]).sum();
                    layer.scale * sum + bias
                })
                .collect();
            out.push(z);
        }
        out
    }

    fn rows(&self, layer: usize) -> std::sync::Arc<Vec<Vec<(u32, i32)>>> {
        use std::sync::{Mutex, OnceLock};
        type Cache = Mutex<std::collections::HashMap<(usize, usize), std::sync::Arc<Vec<Vec<(u32, i32)>>>>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();
        let key = (self.layers[layer].weights.as_ptr() as usize, layer);
        let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let mut guard = cache.lock().expect("cache");
        guard.entry(key).or_insert_with(|| std::sync::Arc::new(self.layers[layer].sparse_rows())).clone()
    }

    /// `max |z_i|` over the wires of each layer and over the first `count`
    /// test inputs (what the moduli are sized for).
    pub fn maxima(&self, count: usize) -> Vec<f64> {
        use rayon::prelude::*;
        let count = count.min(self.samples());
        let identity = || vec![0f64; self.layers.len()];
        (0..count)
            .into_par_iter()
            .map(|k| {
                self.forward(&self.input(k))
                    .iter()
                    .map(|z| z.iter().fold(0f64, |acc, v| acc.max(v.abs())))
                    .collect::<Vec<f64>>()
            })
            .reduce(identity, |a, b| a.iter().zip(&b).map(|(x, y)| x.max(*y)).collect())
    }

    /// The predicted class of an output vector.
    pub fn argmax(z: &[f64]) -> usize {
        z.iter().enumerate().fold((0, f64::NEG_INFINITY), |best, (i, &v)| if v > best.1 { (i, v) } else { best }).0
    }

    /// Reads `models/NAME` and the test set it names from `root`.
    pub fn load(root: &Path, name: &str) -> Result<Self, String> {
        let dir = root.join(name);
        let count = npy::read_ints(&dir.join("n_layers.npy"))?.1[0] as usize;
        let mut layers = Vec::new();
        for i in 0..count {
            let kind = npy::read_string(&dir.join(format!("kind{i}.npy")))?;
            let (k_shape, k) = npy::read_ints(&dir.join(format!("K{i}.npy")))?;
            let weights: Vec<i32> = k.iter().map(|&v| v as i32).collect();
            let scale = npy::read_floats(&dir.join(format!("s{i}.npy")))?.1[0];
            let bias = npy::read_floats(&dir.join(format!("b{i}.npy")))?.1;
            let shape = npy::read_ints(&dir.join(format!("shape{i}.npy")))?.1;
            let stride = npy::read_ints(&dir.join(format!("stride{i}.npy")))?.1[0] as usize;
            let pad = npy::read_ints(&dir.join(format!("pad{i}.npy")))?.1[0] as usize;
            layers.push(match kind.as_str() {
                "dense" => Layer::dense(weights, k_shape[0], k_shape[1], scale, bias),
                "conv" => Layer::conv(
                    weights,
                    k_shape[0],
                    k_shape[1],
                    k_shape[2],
                    shape[1] as usize,
                    shape[2] as usize,
                    stride,
                    pad,
                    scale,
                    bias,
                ),
                other => return Err(format!("unknown layer kind {other}")),
            });
        }
        let dataset = npy::read_string(&dir.join("dataset.npy"))?;
        let data = root.join(&dataset);
        let x_test = npy::read_bytes(&data.join("x_test.npy"))?.1;
        let y_test = npy::read_bytes(&data.join("y_test.npy"))?.1;
        Ok(Self { name: name.to_owned(), layers, x_test, y_test })
    }

    /// A random network of dense layers with the given widths (`widths[0]`
    /// inputs), weights in `[−max_weight, max_weight]`, and `samples` random
    /// inputs: for tests and for runs without the artifact's models.
    pub fn synthetic(name: &str, widths: &[usize], max_weight: i32, samples: usize, seed: u64) -> Self {
        let mut rng = crate::ckks::Prng::new(seed, "synthetic-net");
        let mut layers = Vec::new();
        for pair in widths.windows(2) {
            let (n_in, n_out) = (pair[0], pair[1]);
            let span = 2 * max_weight as u64 + 1;
            let weights: Vec<i32> = (0..n_in * n_out).map(|_| rng.below(span) as i32 - max_weight).collect();
            // A scale that keeps the wires of order one.
            let scale = 1.0 / (f64::from(max_weight) * (n_in as f64).sqrt());
            let bias: Vec<f64> = (0..n_out).map(|_| rng.unit() - 0.5).collect();
            layers.push(Layer::dense(weights, n_out, n_in, scale, bias));
        }
        let x_test: Vec<u8> = (0..samples * widths[0]).map(|_| rng.below(256) as u8).collect();
        let mut net = Self { name: name.to_owned(), layers, x_test, y_test: vec![0; samples] };
        net.y_test =
            (0..samples).map(|k| Self::argmax(net.forward(&net.input(k)).last().expect("layers")) as u8).collect();
        net
    }

    /// As [`Net::synthetic`], with a convolution first: `channels` kernels of
    /// side `f` and the given stride and padding on a `(c_in, side, side)`
    /// input, then dense layers of the given widths.
    #[allow(clippy::too_many_arguments)]
    pub fn synthetic_conv(
        name: &str,
        c_in: usize,
        side: usize,
        channels: usize,
        f: usize,
        stride: usize,
        pad: usize,
        widths: &[usize],
        max_weight: i32,
        samples: usize,
        seed: u64,
    ) -> Self {
        let mut rng = crate::ckks::Prng::new(seed, "synthetic-conv");
        let span = 2 * max_weight as u64 + 1;
        let kernel: Vec<i32> = (0..channels * c_in * f * f).map(|_| rng.below(span) as i32 - max_weight).collect();
        let m = (side + 2 * pad - f) / stride + 1;
        let n_out = channels * m * m;
        let scale = 1.0 / (f64::from(max_weight) * ((c_in * f * f) as f64).sqrt());
        let bias: Vec<f64> = (0..n_out).map(|_| rng.unit() - 0.5).collect();
        let first = Layer::conv(kernel, channels, c_in, f, side, side, stride, pad, scale, bias);
        let mut all_widths = vec![n_out];
        all_widths.extend_from_slice(widths);
        let tail = Self::synthetic(name, &all_widths, max_weight, 1, seed + 1);
        let mut layers = vec![first];
        layers.extend(tail.layers);
        let x_test: Vec<u8> = (0..samples * c_in * side * side).map(|_| rng.below(256) as u8).collect();
        let mut net = Self { name: name.to_owned(), layers, x_test, y_test: vec![0; samples] };
        net.y_test =
            (0..samples).map(|k| Self::argmax(net.forward(&net.input(k)).last().expect("layers")) as u8).collect();
        net
    }
}

/// A reader for the few `.npy` layouts the artifact uses.
pub mod npy {
    use std::path::Path;

    struct Array {
        descr: String,
        shape: Vec<usize>,
        data: Vec<u8>,
    }

    fn read(path: &Path) -> Result<Array, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let bad = || format!("{}: not an npy file", path.display());
        if bytes.len() < 10 || &bytes[..6] != b"\x93NUMPY" {
            return Err(bad());
        }
        let (header_len, offset) = match bytes[6] {
            1 => (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10),
            2 | 3 => {
                if bytes.len() < 12 {
                    return Err(bad());
                }
                (u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize, 12)
            }
            _ => return Err(bad()),
        };
        let header = std::str::from_utf8(bytes.get(offset..offset + header_len).ok_or_else(bad)?).map_err(|_| bad())?;
        let field = |key: &str| -> Option<&str> {
            let start = header.find(key)? + key.len();
            Some(header[start..].trim_start_matches([':', ' ']))
        };
        let descr_field = field("'descr'").ok_or_else(bad)?;
        let descr = descr_field.trim_start_matches('\'').split('\'').next().ok_or_else(bad)?.to_owned();
        if field("'fortran_order'").ok_or_else(bad)?.starts_with("True") {
            return Err(format!("{}: Fortran order is not supported", path.display()));
        }
        let shape_field = field("'shape'").ok_or_else(bad)?;
        let inner = shape_field.trim_start_matches('(').split(')').next().ok_or_else(bad)?;
        let shape: Vec<usize> = inner
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<usize>().map_err(|_| bad()))
            .collect::<Result<_, _>>()?;
        Ok(Array { descr, shape, data: bytes[offset + header_len..].to_vec() })
    }

    fn count(shape: &[usize]) -> usize {
        shape.iter().product()
    }

    pub fn read_ints(path: &Path) -> Result<(Vec<usize>, Vec<i64>), String> {
        let array = read(path)?;
        let n = count(&array.shape);
        let values = match array.descr.as_str() {
            "<i8" => array.data.chunks_exact(8).take(n).map(|c| i64::from_le_bytes(c.try_into().expect("8"))).collect(),
            "<i4" => array
                .data
                .chunks_exact(4)
                .take(n)
                .map(|c| i64::from(i32::from_le_bytes(c.try_into().expect("4"))))
                .collect(),
            "|u1" => array.data.iter().take(n).map(|&b| i64::from(b)).collect(),
            other => return Err(format!("{}: integer type {other} is not supported", path.display())),
        };
        Ok((array.shape, values))
    }

    pub fn read_floats(path: &Path) -> Result<(Vec<usize>, Vec<f64>), String> {
        let array = read(path)?;
        let n = count(&array.shape);
        let values = match array.descr.as_str() {
            "<f8" => array.data.chunks_exact(8).take(n).map(|c| f64::from_le_bytes(c.try_into().expect("8"))).collect(),
            "<f4" => array
                .data
                .chunks_exact(4)
                .take(n)
                .map(|c| f64::from(f32::from_le_bytes(c.try_into().expect("4"))))
                .collect(),
            other => return Err(format!("{}: float type {other} is not supported", path.display())),
        };
        Ok((array.shape, values))
    }

    pub fn read_bytes(path: &Path) -> Result<(Vec<usize>, Vec<u8>), String> {
        let array = read(path)?;
        if array.descr != "|u1" {
            return Err(format!("{}: expected bytes, found {}", path.display(), array.descr));
        }
        let n = count(&array.shape);
        Ok((array.shape, array.data[..n].to_vec()))
    }

    /// A zero-dimensional unicode string (`<U…`, UTF-32).
    pub fn read_string(path: &Path) -> Result<String, String> {
        let array = read(path)?;
        if !array.descr.starts_with("<U") {
            return Err(format!("{}: expected a string, found {}", path.display(), array.descr));
        }
        Ok(array
            .data
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().expect("4")))
            .take_while(|&c| c != 0)
            .filter_map(char::from_u32)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_convolution_unrolls_like_its_definition() {
        // One 3x3 kernel, stride 2, padding 1, on a 4x4 single-channel map.
        let weights: Vec<i32> = (1..=9).collect();
        let layer = Layer::conv(weights.clone(), 1, 1, 3, 4, 4, 2, 1, 1.0, vec![0.0; 4]);
        assert_eq!(layer.out_side(), 2);
        let rows = layer.sparse_rows();
        // Output (0, 0) reads rows −1..1, cols −1..1: the kernel's lower
        // right 2x2 block on pixels (0,0), (0,1), (1,0), (1,1).
        assert_eq!(rows[0], vec![(0, 5), (1, 6), (4, 8), (5, 9)]);
        // Output (1, 1) reads rows 1..3, cols 1..3: the whole kernel.
        let expected: Vec<(u32, i32)> =
            (0..3).flat_map(|u| (0..3).map(move |v| (((1 + u) * 4 + 1 + v) as u32, (u * 3 + v + 1) as i32))).collect();
        assert_eq!(rows[3], expected);
    }

    #[test]
    fn synthetic_networks_evaluate() {
        let net = Net::synthetic("t", &[6, 5, 4, 3], 3, 8, 1);
        let outputs = net.forward(&net.input(0));
        assert_eq!(outputs.iter().map(Vec::len).collect::<Vec<_>>(), vec![5, 4, 3]);
        let maxima = net.maxima(8);
        assert!(maxima.iter().all(|&m| m > 0.0 && m < 100.0), "{maxima:?}");
        let conv = Net::synthetic_conv("c", 1, 6, 2, 3, 2, 1, &[4, 3], 3, 4, 2);
        assert_eq!(conv.layers[0].n_out, 2 * 3 * 3);
        assert_eq!(conv.forward(&conv.input(1)).last().unwrap().len(), 3);
    }
}
