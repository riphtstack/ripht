//! The per-request floor: what one trivial request costs in-process.
//!
//! Timing only means something in an optimized build, so the test exists in
//! release builds alone:
//! `cargo test -p ripht-php-sapi --release --test request_floor -- --test-threads=1`.
#![cfg(all(php_linked, not(debug_assertions)))]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ripht_php_sapi::{Engine, WebRequest};

const WARM_UP: usize = 50;
const RUNS: usize = 200;
const FLOOR: Duration = Duration::from_micros(500);

#[test]
fn one_line_script_p50_stays_under_half_a_millisecond() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php");
    let run = || {
        let request = WebRequest::get()
            .build(&script)
            .expect("the request builds");
        let started = Instant::now();
        let result = Engine::execute(request).expect("the script runs");
        let elapsed = started.elapsed();
        assert_eq!(result.body(), b"Hello from PHP!");
        elapsed
    };

    for _ in 0..WARM_UP {
        run();
    }
    let mut timings: Vec<Duration> = (0..RUNS)
        .map(|_| run())
        .collect();
    timings.sort_unstable();
    let p50 = timings[RUNS / 2];

    assert!(p50 < FLOOR, "one-line p50 is {p50:?}, over {FLOOR:?}");
}
