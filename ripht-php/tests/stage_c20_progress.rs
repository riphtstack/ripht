//! C20 (#10) stage gate: the scope's opt-in progress channel — the upward/output edge,
//! dual to `carried()`'s downward/input edge. A work reports opaque `Progress` updates
//! via `Context::report` that flow up to a consumer reading a `Channel<Progress>` while
//! the work runs; core stamps `Progress::source` for fan-in demux, `withProgress`
//! inherits the sink down the whole subtree with no re-threading, and `report()` is a
//! non-blocking drop-on-full try-send that never blocks or faults the observed work.
//! Drives the PHP stage script through the `run_php` host binary and asserts every case
//! reported green: opt-in read-while-running, fan-in provenance/demux, subtree depth,
//! zero-cost-when-unobserved, full-sink-drops-never-blocks, consumer-gone liveness, and
//! input/output independence.
//!
//! Run serially with the rest of the suite: `cargo test -- --test-threads=1`.

use std::path::PathBuf;
use std::process::Command;

/// Runs a PHP stage script under `php/` via the host binary, returns its stdout.
fn run_stage(script_rel: &str) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("php")
        .join(script_rel);
    let output = Command::new(env!("CARGO_BIN_EXE_run_php"))
        .arg(&script)
        .output()
        .expect("spawn run_php host");
    assert!(
        output.status.success(),
        "run_php exited non-zero for {script_rel}: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("stage stdout is utf8")
}

#[test]
fn c20_progress_all_cases_green() {
    let stdout = run_stage("tests/c20_progress.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C20 progress stage reported failures:\n{stdout}",
    );
}
