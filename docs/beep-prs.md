# BEEP v2 with projected Reed–Solomon codes

Select `beep-prs` for the experimental single-commitment BitZ opener.
This is shorthand for `beep-prs:1:4`. In `beep-prs:r:k`, level zero has
rate 2⁻ʳ and folds k lane variables. For example, the following commands
open 2²² committed bits at rate 1/2 and rate 1/8, respectively.

```sh
cargo run --locked --release --features span-metrics --bin bitz -- 22 --profile beep-prs
cargo run --locked --release --features span-metrics --bin bitz -- 22 --profile beep-prs:3:4
```

In Rust, pass `LigeritoSelection::BEEP_PRS` to the same entry points that
accept `LigeritoSelection::BEEP`. The two profiles share BEEP v2's order
of messages. The prover commits before the verifier samples the DEEP
points for that level. All folds at that level use prefixes of this set
of points. BitZ draws the first level's points in Round 0.

Each recursive level halves the rate and folds up to three variables.
The PRS ladder stops at exactly five residual variables so the smallest
parent dimension is 32. For m = log₂(committed bits), the profile requires
20 ≤ m ≤ 35, 1 ≤ r ≤ 10, 1 ≤ k < m − 12 and block lengths at most 2³⁰.
A configuration must also pass the existing round and query budget checks.
The joint, merged, logarithmic, lookup, hybrid and atomic grinding paths
retain their existing BEEP restrictions.

## The code

We use Venkatesan Guruswami and Kai Zhe Zheng's *Near-Capacity
List-Decoding and Polynomial Commitment Schemes via Augmented and
Projected Reed-Solomon Codes*, §§2.2 and 4.3. Write K for the dimension
of one lane, n for its encoded length, and P for a point of order 2³² on
the binary curve in [prs.rs](../vendor/flock-mod/crates/flock-core/src/pcs/ligerito/prs.rs).
The evaluation points xⱼ are the first coordinates of P + j(2³²/n)P.
The encoder uses the (1, X) recursion of §2.2, including its polynomial
scaling factors. For each lane polynomial F, equation (14) gives

```text
C(F)[j] = F(xⱼ) + ∑_{u=1}^7 ω[j,u] F(x_{(j+u) mod n}).
```

The same weights apply to all lanes. At each code switch the prover
applies the transpose of the projection followed by the transpose of the
elliptic FFT to the query coefficients. The verifier regenerates only the
queried windows. It evaluates their generator rows on the folded prefix
and the 32 residual indices. Merkle leaves still contain one symbol per
lane. The proof carries no extra weights or curve points.

## Parameters and assumptions

Theorem 4.5 assumes independent uniform weights. This implementation
models BLAKE3 XOF as a public random oracle. For each row its input is
the ASCII string `flock/beep-prs/elliptic/w8/f128/v1`, one byte each for
log₂ K and log₂ n, and the zero-based row index as a little-endian u64.
The first 112 output bytes give seven consecutive field elements in the
field crate's little-endian representation. The profile fixes this setup
before commitment. The statement and the BEEP transcript distinguish
the projected code from ordinary RS.

For window width w = 8, take q = 2¹²⁸, t = K + d and ε = d/n.
The function `prs::radius` chooses the least positive integer d for which
the following upper bounds on the base-two logarithms of the failure
terms in Theorem 4.5 are all at most −164.

```text
n + K − 127d
(w+1)n + 1 + r(K−r)⌈log₂ r⌉ + n⌈log₂(r+1)⌉ + 128r(w−r−d)     (2 ≤ r ≤ w)
```

The first bound uses binom(n,t) ≤ 2ⁿ. Summing the eight terms gives
at most 2⁻¹⁶¹ per code over the ideal setup coins. The BEEP solver uses
list size 8 and ⌊8(n−K)/9⌋ − d correctable errors. The same list bound
applies to the interleaving by Lemma A.2. The solver uses this radius in
both the DEEP thresholds and the query miss probability.

The round estimates are conditional on a good setup. The theorem gives
a probability over the weights and does not certify the particular
BLAKE3 outputs. These checks do not establish end-to-end Fiat–Shamir
security or zero knowledge.

## Checks

```sh
cargo test --locked --release --manifest-path vendor/flock-mod/Cargo.toml -p flock-core --lib prs
cargo test --locked --release --lib beep_prs -- --nocapture
cargo test --locked --release --test ligerito_protocols
```

The first command checks the curve, the projection against direct polynomial
evaluation, the transpose, the verifier's residual and changes to opened rows.
The second checks the ladders and prints the serialized opening sizes for
paired standalone proofs. Each pair uses the same 2²² bits, lane folds
(4, 3, 3) and rates. The transcript derives a separate claim for each root.
The byte count includes Round 0, the transcript and hints, and excludes the
public commitment and statement. The last command exercises the CM-AND
relation and the serialized configuration report.

For this deterministic fixture the verifier accepted the following openings.
Merkle path lengths depend on the sampled positions, so other inputs can
give different byte counts.

| Round target | Initial rate | RS queries | PRS queries | RS bytes | PRS bytes |
| ---: | ---: | --- | --- | ---: | ---: |
| 100 | 1/2 | 169, 85, 57 | 116, 62, 48 | 115,908 | 92,124 |
| 100 | 1/8 | 57, 43, 34 | 45, 38, 35 | 72,172 | 65,724 |
| 128 | 1/2 | 225, 113, 75 | 155, 82, 64 | 144,388 | 114,372 |
