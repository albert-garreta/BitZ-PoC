//! Which thread a prover's entry point runs on ([`in_pool`]): a lone caller
//! moves onto a pool worker, callers that overlap stay on their own threads,
//! and so does the next caller for a second after an overlap. One test, so
//! that no other caller in this process disturbs the sequence.
#![cfg(feature = "parallel")]

use std::sync::{Arc, Barrier};
use std::time::Duration;

use bitz::utils::parallel::{in_pool, wide};

fn on_a_worker() -> bool {
    rayon::current_thread_index().is_some()
}

#[test]
fn a_lone_caller_moves_into_the_pool_and_overlapping_callers_stay() {
    // Alone: on a worker; an entry point called from there stays, and so
    // does the caller of `wide` that is not on the narrow pool (inside, it
    // either hops to the wide pool's worker or stays on this one).
    assert!(!on_a_worker());
    assert!(in_pool(on_a_worker));
    assert!(in_pool(|| in_pool(on_a_worker)));
    assert!(in_pool(|| wide(on_a_worker)));
    assert!(!wide(on_a_worker));
    assert!(!on_a_worker());

    // A second caller while the first is inside stays on its thread; the
    // first one, which was alone when it entered, is on a worker.
    let inside = Arc::new(Barrier::new(2));
    let leave = Arc::new(Barrier::new(2));
    let first = {
        let (inside, leave) = (Arc::clone(&inside), Arc::clone(&leave));
        std::thread::spawn(move || {
            in_pool(|| {
                inside.wait();
                leave.wait();
                on_a_worker()
            })
        })
    };
    inside.wait();
    assert!(!in_pool(on_a_worker));
    // A nested entry on the staying thread is the same caller, not an overlap.
    assert!(!in_pool(|| in_pool(on_a_worker)));
    leave.wait();
    assert!(first.join().expect("first caller"));

    // Just after an overlap a lone caller still stays; a second later it
    // moves again.
    assert!(!in_pool(on_a_worker));
    std::thread::sleep(Duration::from_millis(1100));
    assert!(in_pool(on_a_worker));

    // The task's panic reaches the caller, and the entry is free afterwards.
    let panicked = std::panic::catch_unwind(|| in_pool(|| panic!("task panic")));
    assert!(panicked.is_err());
    assert!(in_pool(on_a_worker));
}
