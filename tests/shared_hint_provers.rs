//! Provers as tasks of one rayon pool, all on one hint whose column packing
//! no prover has built yet. The first prover to need the packing builds it
//! on the pool, and a worker that waits there for a stolen part runs
//! whatever else is queued: possibly another prover of the same hint, nested
//! on its stack. Were the packing built inside the hint's lazy cell, that
//! prover would block on the cell its own thread is filling, and every
//! prover of the hint would hang behind it.
#![cfg(feature = "parallel")]

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bitz::bitz::Shape;
use bitz::piop::spartan::protocol::bitz_opener::{
    BitZLigerito, BitZOpener, prove_standalone, standalone_evaluation, verify_standalone,
};

/// More workers than most machines have cores, so that some of them are
/// between jobs, free to steal parts of the packing, while others prove.
const THREADS: usize = 32;
/// More provers than workers: some are still queued while the packing runs.
const PROVERS: usize = 40;
/// One fresh hint per round: with the packing built inside the cell, the
/// provers hang in some rounds and not in others. On an Apple M5 Pro (6+12
/// cores), five rounds caught the hang in 20 runs of 20.
const ROUNDS: u64 = 5;
/// A round takes about 3 s in a debug build on 18 cores and about 45 s of
/// CPU time, so a single core still finishes it inside the limit; a hang
/// lasts for good.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Random committed bits for `shape`, one row of words per column.
fn bits(shape: &Shape, seed: u64) -> Vec<Vec<u64>> {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..shape.columns())
        .map(|_| (0..shape.rows() / 64).map(|_| next()).collect())
        .collect()
}

#[test]
fn provers_in_one_pool_share_a_fresh_hint() {
    // 2^22 bits: the packing of their 512 columns runs as 8 parallel parts.
    // The unique-decoding ladder: the cheaper proof (no Round 0).
    let shape = Shape::reference(22).unwrap();
    let opener = Arc::new(
        BitZOpener::new(
            shape.layout(),
            BitZLigerito::parse("udr:1:4", 100).unwrap(),
            100,
        )
        .unwrap(),
    );
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(THREADS)
            .stack_size(8 << 20)
            .build()
            .unwrap(),
    );
    for round in 0..ROUNDS {
        let hint = Arc::new(opener.commit(bits(&shape, round + 1)).unwrap());
        let claimed = standalone_evaluation(&opener, &hint).unwrap();
        // The provers run from a thread of their own, so that a hang fails
        // the test after `TIMEOUT` instead of hanging it.
        let (send, receive) = mpsc::channel();
        {
            let (opener, hint, pool) = (Arc::clone(&opener), Arc::clone(&hint), Arc::clone(&pool));
            std::thread::spawn(move || {
                let proofs = Mutex::new(Vec::with_capacity(PROVERS));
                pool.scope(|scope| {
                    for _ in 0..PROVERS {
                        scope.spawn(|_| {
                            let proof = prove_standalone(&opener, &hint, claimed).unwrap();
                            proofs.lock().unwrap().push(proof);
                        });
                    }
                });
                let _ = send.send(proofs.into_inner().unwrap());
            });
        }
        let proofs = match receive.recv_timeout(TIMEOUT) {
            Ok(proofs) => proofs,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "round {round}: {PROVERS} provers on one fresh hint did not finish in {TIMEOUT:?}"
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("round {round}: a prover failed"),
        };
        assert!(
            proofs.iter().all(|proof| *proof == proofs[0]),
            "round {round}"
        );
        verify_standalone(&opener, &hint.commitment, claimed, &proofs[0]).unwrap();
    }
}
