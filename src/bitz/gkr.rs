//! Their `gkr` crate: the layer-by-layer sumcheck reduction of a batched
//! grand product, from a claim on the output layer down to the leaves.
//!
//! Each layer binds the joint point MSB-first (the top remaining index bit
//! each round, halves rather than adjacent pairs), sends the two
//! non-constant Gruen coefficients `[factor·Σ_endpoint, factor·Σ_∞]`, then
//! the two children at the bound point and one more challenge to select
//! between them. Points are little-endian outside (`coordinate j ↔ index
//! bit j`) and reversed inside so front-to-back iteration binds the MSB.

use std::collections::VecDeque;

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use super::eq_factor;
use super::kernels;
use super::transcript::{ProverState, VerifierState};
use crate::cfg_into_iter;
use crate::poly::utils::build_eq_x_r_vec;
use field::Gf128 as Gf;

/// Work-splitting granularity for the per-round passes (their
/// `PARALLEL_MIN_LANES`).
const PARALLEL_MIN_LANES: usize = 1 << 12;

pub(crate) type Point = VecDeque<Gf>;

/// Whether [`prove_dense_rounds`] keeps the column weights `eq_c` of its
/// in-tree rounds inside the left half ([`kernels::Left`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Weighing {
    /// Every slot multiplies by its column weight.
    Off,
    /// The first fused in-tree round for which weighing pays
    /// ([`weighing_pays`]) multiplies the left half by `eq_c`, in place of
    /// its slots' own multiplies (on few threads the layer's first round
    /// already does, as it forms them, when weighing pays from it), and the
    /// in-tree rounds after it skip them — on layers [`weighable`] by their
    /// point.
    On,
    /// The left half arrives multiplied by `eq_c` already.
    Carried,
}

/// Whether a layer at the point with little-endian coordinates `external`
/// (the low `s` of them column coordinates) can carry `eq_c` in its left
/// half: it needs column coordinates, at least one in-tree round, and
/// every weight invertible, i.e. no column coordinate equal to 0 or 1 —
/// the weights leave the half again before the column rounds.
pub(crate) fn weighable(external: &[Gf], s: usize) -> bool {
    s > 0
        && external.len() > s
        && external[..s]
            .iter()
            .all(|&z| z != Gf::zero() && z != Gf::one())
}

/// The GKR prover's message interface. A composition may use its own
/// transcript, provided each pair is absorbed before the next challenge.
/// The caller binds the statement and root claim before entering GKR.
pub trait GkrProverTranscript {
    fn write_pair(&mut self, pair: [Gf; 2]);
    fn challenge(&mut self) -> Gf;

    /// Draw after the two terminal children, which has its own native stage.
    fn close_challenge(&mut self) -> Gf {
        self.challenge()
    }
}

/// The matching verifier interface. `read_pair` must absorb exactly the
/// pair returned; the caller rejects any unconsumed proof messages.
pub trait GkrVerifierTranscript {
    fn read_pair(&mut self) -> Option<[Gf; 2]>;
    /// Reject a malformed challenge frame or invalid grinding nonce.
    fn challenge(&mut self) -> Option<Gf>;

    fn close_challenge(&mut self) -> Option<Gf> {
        self.challenge()
    }
}

impl GkrProverTranscript for ProverState {
    fn write_pair(&mut self, pair: [Gf; 2]) {
        self.prover_message(&pair);
    }

    fn challenge(&mut self) -> Gf {
        self.native_scalar(super::grinding::Stage::GkrRound)
    }

    fn close_challenge(&mut self) -> Gf {
        self.native_scalar(super::grinding::Stage::GkrClose)
    }
}

impl GkrVerifierTranscript for VerifierState<'_> {
    fn read_pair(&mut self) -> Option<[Gf; 2]> {
        self.prover_message().ok()
    }

    fn challenge(&mut self) -> Option<Gf> {
        self.native_scalar(super::grinding::Stage::GkrRound).ok()
    }

    fn close_challenge(&mut self) -> Option<Gf> {
        self.native_scalar(super::grinding::Stage::GkrClose).ok()
    }
}

/// `1/x` for every entry (none zero): one inversion and `3(n − 1)`
/// multiplies.
fn batch_inverse(xs: &[Gf]) -> Vec<Gf> {
    let mut prefix = Vec::with_capacity(xs.len());
    let mut acc = Gf::one();
    for &x in xs {
        prefix.push(acc);
        acc = acc * x;
    }
    let mut inv = acc.inverse_or_zero();
    let mut out = vec![Gf::zero(); xs.len()];
    for i in (0..xs.len()).rev() {
        out[i] = inv * prefix[i];
        inv = inv * xs[i];
    }
    out
}

/// The field inversion that taking the column weights out of a left half
/// costs besides its multiply per column (127 squarings and ten multiplies
/// in a chain), counted in multiplies of a pass.
const UNWEIGH_INVERSION: usize = 256;

/// Whether an in-tree round of `slots` slots should start to carry the
/// `columns` column weights in its left half: the in-tree rounds after it
/// have `slots − columns` slots between them, each two multiplies cheaper
/// on a weighted half, and the weights come out again at the first column
/// round for one multiply per column and an inversion. An operation count,
/// not a measured threshold; either answer gives the same proof.
pub(super) fn weighing_pays(slots: usize, columns: usize) -> bool {
    2 * slots.saturating_sub(columns) > columns + UNWEIGH_INVERSION
}

/// The most threads at which a layer's first round, which has no fold
/// pending, stores its left half weighted ([`kernels::round_sums_weigh`])
/// instead of leaving that to the fused round after it: the stores write
/// back the left half that the round only reads, and the round after it
/// saves two multiplies per slot. The rounds of levels 4 and up at
/// `n = 24..28` took 8-12 % less at 1 and 2 threads, 2-8 % less at 4 and,
/// at 5, 2-8 % less at `n = 26` and 3 % less in level 4 at `n = 28` (the
/// prove 0.1-1.3 % less); at 6 threads the large levels gained or lost
/// from run to run, and on all 18 cores, where they are memory-bound, they
/// lost 6 %. Measured on an Apple M5 Pro (6 performance and 12 slower
/// cores); a wrong value costs speed only.
pub(crate) const WEIGH_FIRST_ROUND_MAX_THREADS: usize = 5;

/// Whether the first round of a layer should weigh its left half, by the
/// width of the pool it runs in.
fn weigh_first_round() -> bool {
    #[cfg(feature = "parallel")]
    let threads = rayon::current_num_threads();
    #[cfg(not(feature = "parallel"))]
    let threads = 1;
    threads <= WEIGH_FIRST_ROUND_MAX_THREADS
}

/// The batched product tree: leaves at the bottom, `groups` roots at the
/// top, product pairs `(i, i + half)` on the top index bit.
pub struct GrandProductCircuit {
    leafs: Vec<Gf>,
}

/// All the intermediate witnesses plus the input layer, leaves first.
pub struct LayerWitnesses(Vec<Vec<Gf>>);

impl GrandProductCircuit {
    pub fn new(mut leafs: Vec<Gf>) -> Self {
        if !leafs.is_empty() {
            leafs.resize(leafs.len().next_power_of_two(), Gf::one());
        }
        Self { leafs }
    }

    /// Consumes the leaves: at `2^28` bits they are 4 GiB, and the layers
    /// above them another 4 GiB, so the clone their version makes is what
    /// decides whether the large shape fits in memory.
    pub fn batched_eval(self, groups: usize) -> (Vec<Gf>, LayerWitnesses) {
        let mut witnesses = Vec::with_capacity((self.leafs.len() + 1).ilog2() as usize);
        let mut prev_eval = self.leafs;
        while prev_eval.len() > groups {
            let mid = prev_eval.len() / 2;
            let (l, r) = prev_eval.split_at(mid);
            let eval: Vec<Gf> = cfg_into_iter!(0..mid, PARALLEL_MIN_LANES)
                .map(|i| l[i] * r[i])
                .collect();
            witnesses.push(prev_eval);
            prev_eval = eval;
        }
        (prev_eval, LayerWitnesses(witnesses))
    }
}

/// Proves the reduction from a claim at `point` on the output layer down to
/// a claim on the leaves; returns the leaf point and the claimed leaf MLE
/// value.
pub fn gpgkr_prove(
    ps: &mut impl GkrProverTranscript,
    point: &[Gf],
    witnesses: LayerWitnesses,
) -> (Vec<Gf>, Gf) {
    let mut point = point.to_owned();
    point.reverse();
    let mut point = VecDeque::from(point);
    let mut claim = Gf::zero();
    // Top-most witness layer first: the layers were pushed leaves-first.
    for wnext in witnesses.0.into_iter().rev() {
        (point, claim) = prove_layer(ps, point, wnext);
    }
    let mut point = Vec::from(point);
    point.reverse();
    (point, claim)
}

fn prove_layer(ps: &mut impl GkrProverTranscript, point: Point, mut wnext: Vec<Gf>) -> (Point, Gf) {
    let mid = wnext.len() / 2;
    let (mle_l, mle_r) = wnext.split_at_mut(mid);
    prove_layer_from(ps, point, mle_l, mle_r, 0, Gf::one(), VecDeque::new())
}

/// The dense rounds of one layer from round `skip` on: the first `skip`
/// coordinates of `point` are already bound (their challenges in
/// `next_point`, their eq factors in `factor`) and `mle_l`/`mle_r` are the
/// two halves folded that far.
pub(crate) fn prove_layer_from(
    ps: &mut impl GkrProverTranscript,
    point: Point,
    mle_l: &mut [Gf],
    mle_r: &mut [Gf],
    skip: usize,
    factor: Gf,
    next_point: VecDeque<Gf>,
) -> (Point, Gf) {
    prove_layer_tensor(
        ps,
        point,
        mle_l,
        mle_r,
        skip,
        factor,
        next_point,
        0,
        Weighing::Off,
    )
}

/// [`prove_layer_from`] told that the low `s` index bits are column bits:
/// while in-tree bits remain, the round's eq weight is `eq_y[y]·eq_c[c]`
/// with `y` the row of `2^s` entries, so no `2^{remaining}` eq table is
/// built; once only column bits remain the table is small and built as is.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prove_layer_tensor(
    ps: &mut impl GkrProverTranscript,
    point: Point,
    mle_l: &mut [Gf],
    mle_r: &mut [Gf],
    skip: usize,
    factor: Gf,
    next_point: VecDeque<Gf>,
    s: usize,
    weighing: Weighing,
) -> (Point, Gf) {
    prove_dense_rounds(
        ps, point, mle_l, mle_r, skip, None, factor, next_point, s, weighing,
    )
}

/// The first half of `v` folded with its second: `v[i] + rho·(v[i+half] − v[i])`.
fn fold_halves(v: &mut [Gf], rho: Gf) {
    let half = v.len() / 2;
    let (lo, hi) = v.split_at_mut(half);
    kernels::fold_into(lo, hi, &rho);
}

/// The dense rounds from round `first` on, each round's fold deferred into
/// the next round's pass ([`kernels::fused_fold_round`]): the previous
/// round's challenge sits in `pending` until the next pass folds it in
/// registers while accumulating that round's sums, so every table is swept
/// once per round instead of twice. With a fold pending at entry the halves
/// hold `2^{total − first + 1}` entries each (the unfolded table), else
/// `2^{total − first}`. The folded tables occupy the prefixes. With
/// `weighing`, the in-tree rounds keep the column weights in the left half
/// (it arrives so when `Carried`), and the first column round takes them
/// back out of its `2^s` entries, up to one scalar that the messages and
/// the final left value absorb.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prove_dense_rounds(
    ps: &mut impl GkrProverTranscript,
    point: Point,
    mut mle_l: &mut [Gf],
    mut mle_r: &mut [Gf],
    first: usize,
    mut pending: Option<Gf>,
    mut factor: Gf,
    mut next_point: VecDeque<Gf>,
    s: usize,
    weighing: Weighing,
) -> (Point, Gf) {
    // The eq table a round needs is the one over the coordinates not yet
    // bound, in little-endian (external) order: the external prefix.
    let external: Vec<Gf> = point.iter().rev().copied().collect();
    let total = point.len();
    debug_assert_eq!(
        mle_l.len(),
        1usize << (total - first + usize::from(pending.is_some()))
    );
    let eq_c = if s > 0 && total > s {
        eq_table(&external[..s])
    } else {
        Vec::new()
    };
    let one = [Gf::one()];
    let may_weigh = weighing != Weighing::Off && weighable(&external, s);
    let mut weighted = weighing == Weighing::Carried;
    assert!(
        !weighted || may_weigh,
        "a weighted left half on a layer that cannot carry weights"
    );
    // Once the weights are out, the left half holds its values times a
    // scalar; this is the inverse of that scalar.
    let mut left_scale: Option<Gf> = None;
    // Two rounds per pass ([`kernels::double`]): the challenge drawn before
    // `pending` while both wait to be folded, whether the round at hand was
    // sent by the window before it, and the windows of this layer so far.
    let mut older: Option<Gf> = None;
    let mut sent = false;
    let mut windows = 0usize;

    for (round, z) in point.into_iter().enumerate().skip(first) {
        if std::mem::take(&mut sent) {
            continue;
        }
        let remaining = total - 1 - round;
        let h = 1usize << remaining;
        let in_tree = s > 0 && remaining >= s;
        if weighted && !in_tree {
            // All in-tree bits are bound: the left half's `2^s` entries are
            // indexed by column. Apply the pending fold and take `eq_c` out;
            // the column rounds weigh their slots as usual.
            if let Some(rho) = pending.take() {
                fold_halves(mle_l, rho);
                fold_halves(mle_r, rho);
                mle_l = &mut mle_l[..2 * h];
                mle_r = &mut mle_r[..2 * h];
            }
            assert_eq!(mle_l.len(), eq_c.len());
            // A column and its complement take `z_j` in one weight and
            // `1 − z_j` in the other for every coordinate `j`, so
            // `eq_c[c]·eq_c[!c]` is the same `p = Π z_j(1 − z_j)` for every
            // column `c`. Multiplying by the reversed table leaves `p` times
            // the plain left half: independent multiplies and one inversion,
            // where inverting the weights themselves is a serial chain. The
            // round sums are linear in the left half, so `1/p` goes into
            // `factor` and, at the end, into the left value. (`weighable`
            // keeps `p` nonzero.)
            let scale = (eq_c[0] * eq_c[eq_c.len() - 1]).inverse_or_zero();
            kernels::multiply_reversed(mle_l, &eq_c);
            factor = factor * scale;
            left_scale = Some(scale);
            weighted = false;
        }

        // This round and the next in one pass over a large table: both
        // in-tree with an in-tree round after them (whose pass folds the two
        // challenges), neither sending its value at one (that needs a ninth
        // node sum), a fold pending, and the left half carrying the column
        // weights or taking them in this pass (by the fused round's rule,
        // [`weighing_pays`]).
        if let Some(rho) = pending
            && s > 0
            && remaining >= s + 2
            && z != Gf::zero()
            && external[remaining - 1] != Gf::zero()
            && (weighted || may_weigh && weighing_pays(h, eq_c.len()))
            && kernels::double::opens(mle_l.len(), windows)
        {
            let z_next = external[remaining - 1];
            // Both rounds' eq weight without its two top factors.
            let eq_y = eq_table(&external[s..remaining - 1]);
            let weights = kernels::Weights {
                eq_c: &eq_c,
                eq_y: &eq_y,
            };
            let left = if weighted {
                kernels::Left::Weighted
            } else {
                kernels::Left::Weigh
            };
            weighted = true;
            let folds = match older.take() {
                Some(ra) => kernels::double::Pending::Two(ra, rho),
                None => kernels::double::Pending::One(rho),
            };
            let grid = kernels::double::window_pass(mle_l, mle_r, folds, weights, left);
            // Both challenges stay pending over the `2h` folded entries.
            mle_l = &mut mle_l[..2 * h];
            mle_r = &mut mle_r[..2 * h];
            let (sum_endpoint, sum_inf) = grid.this_round(z_next);
            ps.write_pair([factor * sum_endpoint, factor * sum_inf]);
            let r = ps.challenge();
            next_point.push_back(r);
            factor = factor * eq_factor(r, z);
            let (sum_endpoint, sum_inf) = grid.next_round(r);
            ps.write_pair([factor * sum_endpoint, factor * sum_inf]);
            let r_next = ps.challenge();
            next_point.push_back(r_next);
            factor = factor * eq_factor(r_next, z_next);
            older = Some(r);
            pending = Some(r_next);
            sent = true;
            windows += 1;
            continue;
        }

        // At z = 0 the incoming claim determines the value at zero, so send
        // the value at one. Otherwise send the value at zero as usual.
        let send_one = z == Gf::zero();
        let (eq_flat, eq_y);
        let weights = if s > 0 && remaining >= s {
            eq_y = eq_table(&external[s..remaining]);
            kernels::Weights {
                eq_c: &eq_c,
                eq_y: &eq_y,
            }
        } else {
            eq_flat = eq_table(&external[..remaining]);
            kernels::Weights {
                eq_c: &eq_flat,
                eq_y: &one,
            }
        };

        let (sum_endpoint, sum_inf) = match pending.take() {
            // The two challenges of the window before: both folds in this
            // pass, in-tree, on the window's weighted left half.
            Some(rb) if older.is_some() => {
                debug_assert!(weighted && in_tree && mle_l.len() == 8 * h);
                let ra = older.take().expect("a window's first challenge");
                kernels::double::fold2_round(mle_l, mle_r, ra, rb, weights, send_one)
            }
            Some(rho) => {
                debug_assert_eq!(mle_l.len(), 4 * h);
                let (q01_l, q23_l) = mle_l.split_at_mut(2 * h);
                let (q0_l, q1_l) = q01_l.split_at_mut(h);
                let (q2_l, q3_l) = q23_l.split_at(h);
                let (q01_r, q23_r) = mle_r.split_at_mut(2 * h);
                let (q0_r, q1_r) = q01_r.split_at_mut(h);
                let (q2_r, q3_r) = q23_r.split_at(h);
                let left = if weighted {
                    kernels::Left::Weighted
                } else if in_tree && may_weigh && weighing_pays(h, eq_c.len()) {
                    weighted = true;
                    kernels::Left::Weigh
                } else {
                    kernels::Left::Plain
                };
                kernels::fused_fold_round(
                    q0_l, q1_l, q2_l, q3_l, q0_r, q1_r, q2_r, q3_r, rho, weights, send_one, left,
                )
            }
            None => {
                debug_assert!(!weighted, "a weighted left half always has a fold pending");
                debug_assert_eq!(mle_l.len(), 2 * h);
                let (lo_l, hi_l) = mle_l.split_at_mut(h);
                let (lo_r, hi_r) = mle_r.split_at(h);
                if in_tree && may_weigh && weighing_pays(h, eq_c.len()) && weigh_first_round() {
                    weighted = true;
                    kernels::round_sums_weigh(lo_l, hi_l, lo_r, hi_r, weights, send_one)
                } else {
                    kernels::round_sums(lo_l, hi_l, lo_r, hi_r, weights, send_one)
                }
            }
        };
        ps.write_pair([factor * sum_endpoint, factor * sum_inf]);

        let r = ps.challenge();
        next_point.push_back(r);
        pending = Some(r);
        // The folded table (once `r` is applied) has `h` entries per half;
        // until then the unfolded `2h` stay.
        mle_l = &mut mle_l[..2 * h];
        mle_r = &mut mle_r[..2 * h];
        factor = factor * eq_factor(r, z);
    }
    debug_assert!(!weighted, "the column rounds take the weights out");
    debug_assert!(older.is_none(), "the pass after a window folds both of its challenges");

    if let Some(rho) = pending {
        mle_l[0] = mle_l[0] + rho * (mle_l[1] - mle_l[0]);
        mle_r[0] = mle_r[0] + rho * (mle_r[1] - mle_r[0]);
    }
    if let Some(scale) = left_scale {
        mle_l[0] = mle_l[0] * scale;
    }
    ps.write_pair([mle_l[0], mle_r[0]]);
    let r = ps.close_challenge();
    next_point.push_front(r);
    let claim = mle_l[0] + r * (mle_r[0] - mle_l[0]);
    (next_point, claim)
}

/// `eq(·, point)` over the hypercube, index bit `j` ↔ `point[j]`; `[1]`
/// for the empty point.
pub(crate) fn eq_table(point: &[Gf]) -> Vec<Gf> {
    if point.is_empty() {
        return vec![Gf::one()];
    }
    build_eq_x_r_vec(point, &()).expect("non-empty point")
}

/// Replays `rounds` layers from `claim` at `point`; `None` on any failed
/// check or short read.
#[must_use]
pub fn gpgkr_verify(
    vs: &mut impl GkrVerifierTranscript,
    mut claim: Gf,
    point: &[Gf],
    rounds: u32,
) -> Option<(Vec<Gf>, Gf)> {
    let mut point = point.to_owned();
    point.reverse();
    let mut point = VecDeque::from(point);
    for _ in 0..rounds {
        (point, claim) = verify_layer(vs, claim, point)?;
    }
    let mut point = Vec::from(point);
    point.reverse();
    Some((point, claim))
}

fn verify_layer(
    vs: &mut impl GkrVerifierTranscript,
    mut claim: Gf,
    point: Point,
) -> Option<(Point, Gf)> {
    let one = Gf::one();
    let mut prefix = one;
    let mut next_point: Point = VecDeque::new();

    // Every round divides by its coordinate, and the whole point is known
    // before the first round: one inversion for the layer instead of one per
    // round. A zero coordinate stands as one here; its round takes the other
    // branch and does not read its inverse.
    let divisors: Vec<Gf> = point
        .iter()
        .map(|&z| if z == Gf::zero() { one } else { z })
        .collect();
    let inverses = batch_inverse(&divisors);

    for (z, z_inverse) in point.into_iter().zip(inverses) {
        let [sum_endpoint, suminf] = vs.read_pair()?;
        let (sum0, sum1) = if z == Gf::zero() {
            (claim, sum_endpoint)
        } else {
            let eqjsum0 = (one - z) * sum_endpoint;
            (sum_endpoint, (claim - eqjsum0) * z_inverse)
        };
        let r = vs.challenge()?;
        next_point.push_back(r);
        let factor = eq_factor(r, z);
        let bracket = (sum1 - sum0) + (r - one) * suminf;
        claim = factor * (sum0 + r * bracket);
        prefix = prefix * factor;
    }

    let elem_lr = vs.read_pair()?;
    if prefix * elem_lr[0] * elem_lr[1] != claim {
        return None;
    }
    let r = vs.close_challenge()?;
    next_point.push_front(r);
    claim = elem_lr[0] + r * (elem_lr[1] - elem_lr[0]);
    Some((next_point, claim))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitz::transcript::build_kernel_prover;

    fn field(state: &mut u64) -> Gf {
        let mut next = || {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        };
        Gf::from_polynomial_words([next(), next()])
    }

    #[test]
    fn native_gkr_rejects_malformed_round_and_close_nonces() {
        use crate::bitz::grinding::{Geometry, Policy, Schedule, Stage};
        use crate::bitz::transcript::{Proof, build_prover, build_verifier};

        const ROWS: usize = 4;
        const COLUMNS: usize = 2;
        let schedule = Schedule::new(
            Policy::new(Some(128), 0, 0).unwrap(),
            Geometry::prefix(ROWS, COLUMNS),
        )
        .unwrap();
        let mut state = 0x39A7_53D0;
        let leaves: Vec<_> = (0..1usize << (ROWS + COLUMNS))
            .map(|_| field(&mut state))
            .collect();
        let (roots, witnesses) =
            GrandProductCircuit::new(leaves.clone()).batched_eval(1 << COLUMNS);
        let root_bytes: Vec<_> = roots.iter().flat_map(|root| root.to_bytes()).collect();
        let mut prover = build_prover(b"native-gkr-nonces/v1", b"fixture");
        prover.public_message(root_bytes.as_slice());
        prover.start_native(schedule).unwrap();
        let point = prover.native_vector(Stage::FoldPoint, COLUMNS);
        let root_claim = roots
            .iter()
            .zip(eq_table(&point))
            .fold(Gf::zero(), |sum, (&root, weight)| sum + root * weight);
        let terminal = gpgkr_prove(&mut prover, &point, witnesses);
        let proof = prover.finish();
        assert_eq!(
            terminal.1,
            leaves
                .iter()
                .zip(eq_table(&terminal.0))
                .fold(Gf::zero(), |sum, (&leaf, weight)| sum + leaf * weight)
        );

        let verify = |candidate: &Proof| {
            let mut verifier = build_verifier(b"native-gkr-nonces/v1", b"fixture", candidate);
            verifier.public_message(root_bytes.as_slice());
            verifier.start_native(schedule).unwrap();
            assert_eq!(
                verifier.native_vector(Stage::FoldPoint, COLUMNS).unwrap(),
                point
            );
            let result = gpgkr_verify(&mut verifier, root_claim, &point, ROWS as u32);
            if result.is_some() {
                verifier.check_eof().unwrap();
            }
            result
        };
        assert_eq!(verify(&proof), Some(terminal));

        let mut stages = Vec::new();
        for layer in 0..ROWS {
            stages.extend(std::iter::repeat_n(Stage::GkrRound, COLUMNS + layer));
            stages.push(Stage::GkrClose);
        }
        // One fold-point nonce precedes the GKR records. Each record is a
        // 32-byte field pair followed by its authenticated 8-byte nonce.
        assert_eq!(proof.narg_string.len(), 8 + stages.len() * 40);
        for record in [0, stages.len() - 1] {
            let nonce_start = 8 + record * 40 + 32;
            for remaining in 0..8 {
                let mut truncated = proof.clone();
                truncated.narg_string.truncate(nonce_start + remaining);
                assert!(
                    verify(&truncated).is_none(),
                    "truncated {:?} nonce",
                    stages[record]
                );
            }

            // A changed nonce can still satisfy the small work bound. Find
            // one rejected at this challenge, independently of later GKR
            // equations, so both native transcript adapters are exercised.
            let mut changed = proof.clone();
            let invalid = (0u64..1024).find(|nonce| {
                changed.narg_string[nonce_start..nonce_start + 8]
                    .copy_from_slice(&nonce.to_le_bytes());
                let mut verifier = build_verifier(b"native-gkr-nonces/v1", b"fixture", &changed);
                verifier.public_message(root_bytes.as_slice());
                verifier.start_native(schedule).unwrap();
                assert_eq!(
                    verifier.native_vector(Stage::FoldPoint, COLUMNS).unwrap(),
                    point
                );
                for (index, stage) in stages[..=record].iter().enumerate() {
                    assert!(verifier.read_pair().is_some());
                    let challenge = match stage {
                        Stage::GkrRound => verifier.challenge(),
                        Stage::GkrClose => verifier.close_challenge(),
                        _ => unreachable!("only GKR records"),
                    };
                    if index == record {
                        return challenge.is_none();
                    }
                    assert!(challenge.is_some());
                }
                unreachable!("target record is present");
            });
            assert!(
                invalid.is_some(),
                "a {:?} nonce must fail its work check",
                stages[record]
            );
            assert!(
                verify(&changed).is_none(),
                "invalid {:?} nonce",
                stages[record]
            );
        }
    }

    /// The reversed weight table takes the column weights out of a row up
    /// to the scalar `Π z_j(1 − z_j)`.
    #[test]
    fn reversed_weights_take_the_column_weights_out() {
        let mut state = 0xCA77_1ED0;
        for s in 1..=10 {
            let coordinates: Vec<Gf> = (0..s).map(|_| field(&mut state)).collect();
            let weights = eq_table(&coordinates);
            let product = coordinates
                .iter()
                .fold(Gf::one(), |acc, &z| acc * z * (Gf::one() - z));
            assert_eq!(weights[0] * weights[weights.len() - 1], product, "s={s}");
            let scale = product.inverse_or_zero();
            assert_eq!(product * scale, Gf::one());
            let plain: Vec<Gf> = (0..weights.len()).map(|_| field(&mut state)).collect();
            let mut row: Vec<Gf> = plain.iter().zip(&weights).map(|(&x, &w)| x * w).collect();
            kernels::multiply_reversed(&mut row, &weights);
            for (&got, &want) in row.iter().zip(&plain) {
                assert_eq!(got * scale, want, "s={s}");
            }
        }
    }

    /// Weighing starts only where the in-tree rounds after it save more
    /// multiplies than taking the weights out costs.
    #[test]
    fn weighing_needs_rounds_that_repay_it() {
        // No in-tree round follows: nothing to save.
        assert!(!weighing_pays(1 << 12, 1 << 12));
        // One follows: `2·2^s` multiplies saved for `2^s` and the inversion.
        assert!(weighing_pays(1 << 13, 1 << 12));
        assert!(weighing_pays(1 << 10, 1 << 9));
        assert!(!weighing_pays(1 << 9, 1 << 8));
        // Narrow rows need more rounds to repay the inversion.
        assert!(!weighing_pays(1 << 5, 1 << 2));
        assert!(weighing_pays(1 << 8, 1 << 2));
    }

    /// The forest's JIT levels carry the column weights when the layer is
    /// [`weighable`] and `weighing_pays(2^(s+r), 2^s)`, with `r` in-tree
    /// rounds after the fold: the gate the Falcon branch called
    /// `carrying_worthwhile(s, r)`, checked here on its cases.
    #[test]
    fn carrying_gate_requires_amortized_savings() {
        let mut state = 0xC4_7700;
        let mut gate = |s: usize, r: usize| {
            let external: Vec<Gf> = (0..s + r + 2).map(|_| field(&mut state)).collect();
            weighable(&external, s) && weighing_pays(1 << (s + r), 1 << s)
        };
        assert!(!gate(14, 0));
        assert!(gate(14, 1));
        assert!(!gate(8, 1));
        assert!(gate(9, 1));
        assert!(!gate(1, 1));
        assert!(gate(1, 7));
        assert!(!gate(0, 12));
    }

    /// The dense rounds send the same bytes and reach the same point and
    /// claim whether the column weights ride in the left half or in every
    /// slot: from a plain start, from a half that arrives weighted with a
    /// fold pending at every depth (down to the round before the first
    /// column round), and when a column coordinate is 0 or 1 (no weighing).
    /// The larger shapes are the ones where a plain start weighs
    /// ([`weighing_pays`]).
    #[test]
    fn dense_rounds_weigh_identically() {
        for (tree, s) in [
            (1usize, 3usize),
            (2, 1),
            (3, 4),
            (4, 6),
            (5, 2),
            (6, 7),
            (3, 0),
            (0, 4),
            (2, 8),
            (3, 9),
            (7, 4),
        ] {
            let total = tree + s;
            for special in [None, Some(Gf::zero()), Some(Gf::one())] {
                let mut state = 0x9E37_79B9 ^ (tree * 97 + s) as u64;
                let mut external: Vec<Gf> = (0..total).map(|_| field(&mut state)).collect();
                if let (Some(value), true) = (special, s > 0) {
                    external[s / 2] = value;
                }
                let point: Point = external.iter().rev().copied().collect();
                let factor = field(&mut state);
                let run =
                    |l: &[Gf], r: &[Gf], first: usize, pending: Option<Gf>, weighing: Weighing| {
                        let (mut l, mut r) = (l.to_vec(), r.to_vec());
                        let mut ps = build_kernel_prover(b"dense-weigh/v1", b"instance");
                        let next_point: VecDeque<Gf> = point.iter().take(first).copied().collect();
                        let (p, claim) = prove_dense_rounds(
                            &mut ps,
                            point.clone(),
                            &mut l,
                            &mut r,
                            first,
                            pending,
                            factor,
                            next_point,
                            s,
                            weighing,
                        );
                        (p, claim, ps.finish().narg_string)
                    };
                let label = format!("tree={tree} s={s} special={special:?}");
                let l: Vec<Gf> = (0..1usize << total).map(|_| field(&mut state)).collect();
                let r: Vec<Gf> = (0..1usize << total).map(|_| field(&mut state)).collect();
                let want = run(&l, &r, 0, None, Weighing::Off);
                assert!(
                    run(&l, &r, 0, None, Weighing::On) == want,
                    "plain start {label}"
                );
                // On one thread the first round weighs the left half.
                #[cfg(feature = "parallel")]
                {
                    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
                    assert!(
                        pool.install(|| run(&l, &r, 0, None, Weighing::On)) == want,
                        "plain start, one thread {label}"
                    );
                }
                // `first` rounds in, the last one's challenge pending:
                // `2^{total − first + 1}` entries per half, the low `s` index
                // bits the column. At `first = tree` the first column round
                // is the next one.
                for first in 1..=tree {
                    let len = 1usize << (total - first + 1);
                    let (l, r) = (&l[..len], &r[..len]);
                    let rho = field(&mut state);
                    let want = run(l, r, first, Some(rho), Weighing::Off);
                    assert!(
                        run(l, r, first, Some(rho), Weighing::On) == want,
                        "pending start {first} {label}"
                    );
                    if weighable(&external, s) {
                        let eq_c = eq_table(&external[..s]);
                        let mask = (1usize << s) - 1;
                        let weighted: Vec<Gf> = l
                            .iter()
                            .enumerate()
                            .map(|(i, &x)| eq_c[i & mask] * x)
                            .collect();
                        assert!(
                            run(&weighted, r, first, Some(rho), Weighing::Carried) == want,
                            "carried {first} {label}"
                        );
                    }
                }
            }
        }
    }

    /// [`prove_dense_rounds`] written with the field's operators only: each
    /// round folds both halves in full and sums over the flat eq table.
    #[allow(clippy::too_many_arguments)]
    fn plain_dense_rounds(
        ps: &mut ProverState,
        point: &Point,
        l: &[Gf],
        r: &[Gf],
        first: usize,
        mut pending: Option<Gf>,
        mut factor: Gf,
        mut next_point: VecDeque<Gf>,
    ) -> (Point, Gf) {
        let external: Vec<Gf> = point.iter().rev().copied().collect();
        let total = point.len();
        let (mut l, mut r) = (l.to_vec(), r.to_vec());
        let fold = |v: &mut Vec<Gf>, rho: Gf| {
            let half = v.len() / 2;
            *v = (0..half).map(|i| v[i] + rho * (v[half + i] - v[i])).collect();
        };
        for (round, &z) in point.iter().enumerate().skip(first) {
            if let Some(rho) = pending.take() {
                fold(&mut l, rho);
                fold(&mut r, rho);
            }
            let h = 1usize << (total - 1 - round);
            assert_eq!(l.len(), 2 * h);
            let eq = eq_table(&external[..total - 1 - round]);
            let (mut end, mut inf) = (Gf::zero(), Gf::zero());
            for i in 0..h {
                let (le, re) = if z == Gf::zero() {
                    (l[h + i], r[h + i])
                } else {
                    (l[i], r[i])
                };
                end = end + eq[i] * le * re;
                inf = inf + eq[i] * (l[h + i] - l[i]) * (r[h + i] - r[i]);
            }
            ps.prover_message(&[factor * end, factor * inf]);
            let c: Gf = ps.native_scalar(crate::bitz::grinding::Stage::GkrRound);
            next_point.push_back(c);
            pending = Some(c);
            factor = factor * eq_factor(c, z);
        }
        if let Some(rho) = pending {
            fold(&mut l, rho);
            fold(&mut r, rho);
        }
        ps.prover_message(&[l[0], r[0]]);
        let c: Gf = ps.native_scalar(crate::bitz::grinding::Stage::GkrClose);
        next_point.push_front(c);
        (next_point, l[0] + c * (r[0] - l[0]))
    }

    /// The dense rounds send what the plain reference sends, with every
    /// weighing, from a plain start and with a fold pending, with a zero
    /// among the in-tree coordinates (rounds that send the value at one,
    /// also while the left half is weighted), and in pools on both sides
    /// of [`WEIGH_FIRST_ROUND_MAX_THREADS`]. `(2, 9)` and `(2, 13)` are the
    /// two-in-tree-round layers that weigh from their first round; at
    /// `s = 13` the last in-tree round runs in tasks of half a row.
    #[test]
    fn dense_rounds_match_a_plain_reference() {
        for (tree, s) in [
            (2usize, 9usize),
            (2, 8),
            (2, 13),
            (3, 5),
            (4, 6),
            (6, 3),
            (1, 4),
            (5, 0),
            (0, 3),
        ] {
            let total = tree + s;
            // The coordinate set to zero: the first round's, the last
            // in-tree round's.
            let zeros = if tree > 0 {
                vec![None, Some(total - 1), Some(s)]
            } else {
                vec![None]
            };
            for zero in zeros {
                let mut state = 0x51_7CC1_B727 ^ (tree * 131 + s) as u64;
                let mut external: Vec<Gf> = (0..total).map(|_| field(&mut state)).collect();
                if let Some(j) = zero {
                    external[j] = Gf::zero();
                }
                let point: Point = external.iter().rev().copied().collect();
                let factor = field(&mut state);
                let l: Vec<Gf> = (0..1usize << total).map(|_| field(&mut state)).collect();
                let r: Vec<Gf> = (0..1usize << total).map(|_| field(&mut state)).collect();
                // The dense rounds with `weighing`, or the reference.
                let prove = |l: &[Gf],
                             r: &[Gf],
                             first: usize,
                             pending: Option<Gf>,
                             weighing: Option<Weighing>| {
                    let mut ps = build_kernel_prover(b"dense-reference/v1", b"instance");
                    let next_point: VecDeque<Gf> = point.iter().take(first).copied().collect();
                    let (p, claim) = match weighing {
                        Some(weighing) => {
                            let (mut l, mut r) = (l.to_vec(), r.to_vec());
                            prove_dense_rounds(
                                &mut ps,
                                point.clone(),
                                &mut l,
                                &mut r,
                                first,
                                pending,
                                factor,
                                next_point,
                                s,
                                weighing,
                            )
                        }
                        None => plain_dense_rounds(
                            &mut ps, &point, l, r, first, pending, factor, next_point,
                        ),
                    };
                    (p, claim, ps.finish().narg_string)
                };
                let mut starts: Vec<(usize, Option<Gf>)> = vec![(0, None)];
                for first in 1..=tree {
                    starts.push((first, Some(field(&mut state))));
                }
                for (first, pending) in starts {
                    let len = 1usize << (total - first + usize::from(pending.is_some()));
                    let (l, r) = (&l[..len], &r[..len]);
                    let want = prove(l, r, first, pending, None);
                    let carried = pending.is_some() && weighable(&external, s);
                    let weighted: Option<Vec<Gf>> = carried.then(|| {
                        let eq_c = eq_table(&external[..s]);
                        let mask = (1usize << s) - 1;
                        l.iter().enumerate().map(|(i, &x)| eq_c[i & mask] * x).collect()
                    });
                    let check = |threads: usize| {
                        let label =
                            format!("({tree}, {s}) zero={zero:?} first={first} threads={threads}");
                        for weighing in [Weighing::Off, Weighing::On] {
                            assert!(
                                prove(l, r, first, pending, Some(weighing)) == want,
                                "{weighing:?} {label}"
                            );
                        }
                        if let Some(weighted) = &weighted {
                            assert!(
                                prove(weighted, r, first, pending, Some(Weighing::Carried)) == want,
                                "carried {label}"
                            );
                        }
                    };
                    #[cfg(feature = "parallel")]
                    for threads in [1, 2, WEIGH_FIRST_ROUND_MAX_THREADS + 1] {
                        let pool = rayon::ThreadPoolBuilder::new()
                            .num_threads(threads)
                            .build()
                            .unwrap();
                        pool.install(|| check(threads));
                    }
                    #[cfg(not(feature = "parallel"))]
                    check(1);
                }
            }
        }
    }
}
