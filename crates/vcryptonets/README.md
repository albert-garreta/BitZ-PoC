# vcryptonets: Verifiable CryptoNets on BitZ

A proof system for the encrypted evaluation of a square-activation network under CKKS, after
*Verifiable CryptoNets: Proving Neural-Network Inference on Encrypted Data* (arXiv 2612.12546), with BitZ
as the only commitment scheme.

The paper compiles its PIOP with Basefold over each prime field, and every key switching or rescaling costs
it a committed vector, a range proof (a variant of logUp, power-of-two bounds) and a sumcheck. Here the
prover commits once to the **bits** of the integer witness. Ranges then cost nothing, there is no transform
between a coefficient and an evaluation form, and the PIOP shrinks to one batched quotient, one direct check
and one sumcheck per level.

This is research code: the soundness analysis is a sketch (see "Soundness"), and the code has not been
reviewed.

## The statement

`R = Z_q[Y]/(Y^N + 1)`, `q = ∏ p_u`. The scheme is the paper's proof-friendly CKKS: one ciphertext per input
feature with a batch of `N/2` inputs in its slots, levels as subsets `S_l` of the primes, a key switch with
one balanced digit per prime, and a rescale by the dropped primes (standard or rational).

Public: the parameters, the evaluation keys, the input ciphertexts `c_in`, the output ciphertexts `c_out`,
and the model, or a BitZ commitment to it made once by the model owner. The claim is that `c_out` is the
evaluation of the network on `c_in`. It is a system of congruences modulo `(Y^N + 1, q)`, written out at the
top of `src/protocol.rs`, in three families of integer polynomials:

* the key-switching digits `w_{l,i}[g]`, in `[−2^(u−1), 2^(u−1) + ε)`, `u = u_ks(l)`;
* the rescale remainders `r_l[g][b]`, in the same kind of interval with `u = u_rs(l)`;
* the rescaled values `V_l[g][b]`, any integers (they are used modulo `q_{l+1}`).

`u` is the paper's power-of-two bound (46 to 50 for its networks) and `0 ≤ ε < 2^16` (below): the relation is
the paper's with ranges wider by a factor below `1 + 2^(16−u)`. Neither system is zero knowledge.

## The protocol

Everything runs over `H_q = Z_q[X]/(φ) ≅ ∏_u F_{p_u^4}` (`φ ≡ X^4 − c_u` modulo `p_u`); challenges are
uniform in `H_q` and soundness is argued prime by prime.

1. **Commitment.** One BitZ commitment. A column is one 16-bit limb plane of one committed polynomial; a
   row is a pair (coefficient `k`, bit `j`). A digit or a remainder is stored shifted by `2^(u−1)`, with low
   limbs of weight `2^(16i)` and a top limb of weight `t = ⌈(2^u − 2^(16a))/(2^16 − 1)⌉`, `a = ⌈u/16⌉ − 1`:
   the integers these limbs represent are exactly an interval `[0, 2^u + ε)`. No range proof exists.
2. **Batching.** `ρ`, `τ` from the verifier; congruence `(l, g, c)` gets the coefficient
   `τ^(3l+c)·eq(ρ_l, g)`.
3. **Quotient.** The combination `T ∈ H_q[Y]` has degree `≤ 2N − 2` and `T = (Y^N + 1)·Q`. Since
   `T mod (Y^N − 1) = 2Q`, the prover computes `Q` on the `N`-th roots of unity with cyclic transforms of
   size `N` over the base primes. `Q` travels in the clear (`N − 1` elements of `H_q`), or as a second BitZ
   commitment to its limbs on the same rows.
4. **Evaluation.** `α` from the verifier. Every polynomial `x(Y)` is replaced by `x(α) ∈ H_q`. The prover
   sends the `eq(ρ_l, ·)`-folds of `w(α)`, `r(α)`, `V(α)`, the biases at `ρ_l`, and
   `S_l = ∑_j a_l(j)·Φ_l(lc_l[j](α))`: `lc_l[j]` is the input of square `j` of level `l`,
   `a_l(j) = ∑_g eq(ρ_l, g)·M_{l+1}[g, j]`, and `Φ_l` is a quadratic form in the two components of a
   ciphertext. The verifier evaluates `c_out` and the evaluation keys at `α` and checks
   `T(α) = (α^N + 1)·Q(α)`.
5. **Sumchecks.** One of degree 3 per level reduces `S_l` to `a_l(r_l)` (a claim on the model) and to
   `lc_l(α)` at `r_l`. For `l ≥ 1` that is a claim on `V_{l−1}(α)`. For `l = 0` one sumcheck of degree 2 over
   the inputs reduces it to the model and to `c_in(α)`, which the verifier computes.
6. **Openings.** All claims on the committed bits share the row functional `α^k·2^j`. A random combination
   is one tensor claim `⟨v ⊗ a, bits⟩ = μ` over `H_q`. It is lifted to `Z[X]` (the prover sends the integer
   polynomial `μ'`, degree `≤ 6`, 280 bytes), reduced modulo a random prime `q'` at a random point, and
   opened by BitZ as a claim over `F_q'` (`src/lift.rs`); `q'` has 126 bits minus `log₂` of the number of
   rows, 110 here. A committed quotient is opened the same way.
7. **Model.** `L + 1` claims on the layers and `L + 1` on the biases. With a public model the verifier
   evaluates them (a closed form for the convolution). With a committed model one sumcheck moves them to a
   common point and one more tensor claim is opened against the model owner's commitment
   (`src/weights.rs`).

What disappears with respect to the paper: the commitments over each prime field and the passage of the
witness through them, the range proofs, the committed vector and the sumcheck of every key switching and
rescaling, and their quotients (one batched quotient remains).

### Soundness

A sketch, prime by prime over `F = F_{p_u^4}` (`|F| > 2^180` for primes of 45 bits): a violated congruence
survives the batching with probability at most `(m + 3L)/|F|`, a wrong quotient the evaluation at `α` with
`(2N − 1)/|F|`, each sumcheck with `3·(variables)/|F|`, each combination of claims with `(claims)/|F|`. Each
lift adds about `2^−100`: a sent `μ'` that is not the true integer polynomial differs from it by a nonzero
polynomial with coefficients below `2^250`, which vanishes modulo a random prime of 108 to 113 bits with
probability at most about `2^−100`, and otherwise at the point with probability `6/q'`. What remains is BitZ at its
target, **100 bits**; the paper's system is instantiated at 128. A 128-bit version needs a second projection
in the lift and BitZ at that level.

With a committed model the relation is over the architecture padded to powers of two: a commitment that
puts weights on padded positions (more kernels than declared, say) is a model of that larger class. The
entries are bounded by their bit width.

## Layout of the code

| File | Content |
|---|---|
| `src/zq.rs`, `src/hq.rs` | primes, Barrett arithmetic, negacyclic and cyclic transforms; the ring `H_q` |
| `src/params.rs` | the choice of primes and levels for given scales (after the artifact's) |
| `src/ckks.rs` | encoding, keys, encryption and decryption |
| `src/network.rs` | networks, their plaintext evaluation, the `.npy` reader |
| `src/circuit.rs` | the encrypted evaluation and its trace (digits, remainders, values) |
| `src/layout.rs` | the committed bits and their limb weights |
| `src/sumcheck.rs` | the two sumchecks |
| `src/lift.rs` | from a tensor claim over `H_q` to a BitZ claim over a random prime field |
| `src/weights.rs` | the claims on the model and the model owner's commitment |
| `src/protocol.rs` | setup, prover, verifier |
| `examples/table3.rs` | the runner for the paper's networks |

In the `bitz` crate, `piop/spartan/protocol/bitz_opener.rs` gains the entry point for a tensor claim given
from outside (`bind_external_*`, `prove_external`, `verify_external`).

## Running

```sh
cd crates/vcryptonets
cargo test --release                   # 21 tests, synthetic networks
```

The paper's networks and test sets are those of its artifact
(<https://anonymous.4open.science/r/verifiable-cryptonets-7464/>); they are not in this repository. Unpack
each archive `models/NAME.npz` and `data/SET.npz` into a directory of its name under one root (`unzip`
gives one `.npy` per array), then

```sh
cargo run --release --example table3 -- <root> all                    # fast configuration
cargo run --release --example table3 -- <root> all --ligerito custom:3:4 --commit-quotient
cargo run --release --example table3 -- <root> mnist-16 --threads 1 --accuracy
```

`--public` leaves the model in the statement, `--batch`, `--runs`, `--warmups`, `--target` do what they say.

## Measurements

Apple M5 Pro (18 cores, 24 GB), 2026-12-14, logs in `results/2026-12-14/`. `N = 2^12`, standard rescaling,
committed model, a batch of 2048 inputs, the scales of the paper's Table 3. Times are medians of warm runs in
one process (7 after 3 warm-ups; 5 after 2 on one thread in the fast configuration); the first run of a
process is in the logs. The peak resident memory is that of the whole process on 18 threads, the encrypted
evaluation included. The prover's time is from the evaluation trace to the proof (packing and committing
the witness, the quotient, the PIOP, the openings), as the paper's; the encrypted evaluation, the keys and
the model commitment are outside. The verifier's time includes evaluating the public ciphertexts and keys at
`α`.

**Fast**: BitZ's `fast` ladder (Johnson, rate 1/2, `k = 4`), quotient in the clear.

| Model | bits | Prover 1 thr. | 4 thr. | 18 thr. | Verifier 1 thr. | Proof | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| MNIST-16  | 2^25 | 0.30 s | 0.10 s | 0.075 s | 59 ms  | 486 KiB | 0.5 GiB |
| MNIST-32  | 2^26 | 0.37 s | 0.12 s | 0.085 s | 59 ms  | 522 KiB | 0.6 GiB |
| MNIST-100 | 2^28 | 0.81 s | 0.26 s | 0.15 s  | 61 ms  | 597 KiB | 1.0 GiB |
| CIFAR-128 | 2^28 | 2.82 s | 0.85 s | 0.42 s  | 225 ms | 653 KiB | 4.9 GiB |
| CIFAR-256 | 2^29 | 3.53 s | 1.16 s | 0.51 s  | 225 ms | 763 KiB | 5.5 GiB |
| CIFAR-512 | 2^30 | 5.45 s | 1.67 s | 0.77 s  | 237 ms | 942 KiB | 5.3 GiB |

**Small**: the ladder `custom:3:4` (Johnson, rate 1/8, `k = 4`), quotient committed.

| Model | Prover 1 thr. | 4 thr. | 18 thr. | Verifier 1 thr. | Proof | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|
| MNIST-16  | 0.33 s | 0.13 s | 0.095 s | 61 ms  | 250 KiB | 0.6 GiB |
| MNIST-32  | 0.41 s | 0.15 s | 0.10 s  | 62 ms  | 263 KiB | 0.7 GiB |
| MNIST-100 | 0.85 s | 0.30 s | 0.16 s  | 63 ms  | 326 KiB | 1.4 GiB |
| CIFAR-128 | 2.88 s | 1.02 s | 0.43 s  | 225 ms | 349 KiB | 5.4 GiB |
| CIFAR-256 | 3.58 s | 1.24 s | 0.55 s  | 226 ms | 444 KiB | 5.5 GiB |
| CIFAR-512 | 5.28 s | 1.78 s | 0.92 s  | 236 ms | 603 KiB | 6.4 GiB |

The paper's values (its Table 3: Intel Xeon 6975P-C, 128-bit security):

| Model | Prover 1 thr. | 4 thr. | Verifier | Proof | Memory |
|---|---:|---:|---:|---:|---:|
| MNIST-16  | 4.3 s   | 2.6 s   | 0.25 s | 10.0 MiB | 2.4 GiB  |
| MNIST-32  | 8.3 s   | 4.6 s   | 0.26 s | 11.4 MiB | 4.2 GiB  |
| MNIST-100 | 37.7 s  | 19.6 s  | 0.28 s | 14.1 MiB | 15.1 GiB |
| CIFAR-128 | 55.6 s  | 27.1 s  | 0.72 s | 16.5 MiB | 29.0 GiB |
| CIFAR-256 | 106.0 s | 51.5 s  | 0.75 s | 18.1 MiB | 51.8 GiB |
| CIFAR-512 | 219.0 s | 105.6 s | 0.76 s | 19.9 MiB | 97.3 GiB |

The two sides are not measured alike: another machine, and 100 bits here against 128 there. The artifact
needs Linux on x86-64, so it was not run on this machine.

Proof by part (KiB), fast / small:

| Model | Quotient | PIOP | Witness opening | Model opening |
|---|---:|---:|---:|---:|
| MNIST-16  | 192 / 66 | 3.9 | 161 / 97  | 129 / 82  |
| MNIST-32  | 208 / 67 | 4.4 | 188 / 118 | 121 / 74  |
| MNIST-100 | 208 / 67 | 4.7 | 264 / 181 | 121 / 74  |
| CIFAR-128 | 224 / 67 | 5.9 | 265 / 180 | 158 / 96  |
| CIFAR-256 | 224 / 67 | 6.1 | 350 / 258 | 184 / 113 |
| CIFAR-512 | 224 / 67 | 6.3 | 492 / 394 | 219 / 136 |

With a public model (`--public`) the model's opening disappears and the verifier evaluates the claims on
the model itself: 359 / 169 KiB for MNIST-16 and 468 KiB for CIFAR-512 (small), where the verifier takes
118 ms on 18 threads instead of 54 ms (`final-check.log`).

Other configurations on MNIST-16, 18 threads: `custom:3:4` with the quotient in the clear 375 KiB,
`custom:2:4` 406 KiB, `udr:1:4` (unique decoding, rate 1/2) 587 KiB; the prover's time does not move
(65 to 68 ms).

Encrypted accuracy on the whole test sets (10 000 inputs, `--accuracy`), against the paper's:

| | MNIST-16 | MNIST-32 | MNIST-100 | CIFAR-128 | CIFAR-256 | CIFAR-512 |
|---|---:|---:|---:|---:|---:|---:|
| here  | 97.47 | 99.11 | 99.31 | 73.60 | 76.32 | 77.14 |
| paper | 97.48 | 99.14 | 99.32 | 73.60 | 76.24 | 77.10 |

The primes are this crate's own (of the artifact's sizes), so ciphertexts differ from the artifact's.

## Limits

* `q < 2^126`: the lift works with `u128` residues. This covers the paper's Table 3 (`N = 2^12`, standard
  rescaling). Its Table 4 rows at `N = 2^13`, and rational rescaling at the paper's scales, need a wider
  lift.
* At most 4 primes; a convolution only as the first layer; its index spaces are padded to powers of two.
* The encrypted evaluation is a plain implementation (4 to 6 s for a CIFAR batch on 18 threads); it is not
  part of the proof and was not optimized.
* A three-level network with the single-digit key switch has key-switching noise of the order of
  `σ·N·p_max`, which the scales of the tests cannot absorb; the three-level tests use error-free keys. The
  proof system does not depend on the noise.
* A committed quotient costs 67 KiB of opening. It has the row functional of the witness, so a joint opening
  of the two commitments would remove most of that; it is not implemented. The same holds, with another row
  space, for the model's opening.
