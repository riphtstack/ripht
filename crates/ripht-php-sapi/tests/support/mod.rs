use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use ripht_php_sapi::Engine;

pub type Case = (&'static str, fn());

/// Runs `cases` in order after `setup`, then shuts the engine down.
///
/// One engine serves the process, its configuration must precede the first
/// start, and the cases share process-wide INI and trace state, so they run in
/// a fixed order rather than as separate tests.
pub fn run_cases(
    suite: &'static str,
    cases: &'static [Case],
    expected: usize,
    setup: fn(),
) {
    assert_eq!(cases.len(), expected, "{suite} case table is incomplete");

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        setup();

        for &(name, case) in cases {
            eprintln!("[{suite}] {name}");
            case();
        }
    }));

    Engine::shutdown();

    if let Err(payload) = outcome {
        resume_unwind(payload);
    }
}
