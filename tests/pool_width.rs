//! The pools a lone caller's work runs in ([`in_pool`], [`wide`]) are as
//! wide as rayon's global pool allows, the thread count the application
//! chose: they follow neither the machine's cores nor flock's all-core
//! pool, which reads `RAYON_NUM_THREADS` only. A process builds its global
//! pool once, so the test runs itself again as a child for each width.
#![cfg(feature = "parallel")]

use std::process::Command;

use bitz::utils::parallel::{in_pool, wide};

const WIDTH: &str = "BITZ_TEST_GLOBAL_POOL_THREADS";
const TEST: &str = "the_pools_are_as_wide_as_the_global_pool";

#[test]
fn the_pools_are_as_wide_as_the_global_pool() {
    let performance = flock_core::perf_core_count_cached();
    let Ok(width) = std::env::var(WIDTH) else {
        // One thread; and one more than the performance cores, where the
        // caller's task and its large blocks have different widths.
        for width in [1, performance + 1] {
            let child = Command::new(std::env::current_exe().expect("the test binary"))
                .args(["--exact", TEST])
                .env(WIDTH, width.to_string())
                .output()
                .expect("run the test binary");
            assert!(
                child.status.success(),
                "global pool of {width} threads:\n{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
        }
        return;
    };
    let width: usize = width.parse().expect("a thread count");
    rayon::ThreadPoolBuilder::new()
        .num_threads(width)
        .build_global()
        .expect("the first use of rayon in this process");
    let threads = || {
        (
            rayon::current_thread_index().is_some(),
            rayon::current_num_threads(),
        )
    };
    assert_eq!(threads(), (false, width));
    assert_eq!(in_pool(threads), (true, width.min(performance)));
    assert_eq!(in_pool(|| wide(threads)), (true, width));
    assert_eq!(wide(threads), (false, width));
}
