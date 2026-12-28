//! Helpers shared by the integration tests.
#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;

use ripht_php_sapi::{
    AbortReason, Engine, ResponseHeader, ResponseSink, SinkResult,
};

pub type Case = (&'static str, fn());

pub fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// A response sink that keeps nothing.
pub struct DiscardSink;

impl ResponseSink for DiscardSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}
}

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
