//! C19 stage gate: `Threw` gains captured `file:line` backtrace frames, taken AT
//! THE CATCH, that cross a far-side crossing. Drives the PHP stage script through
//! the `run_php` host binary and asserts every case reported green: a local catch
//! carries the throw-site frame, a deterministic in-process crossing returns a
//! `Threw` still carrying far-side frames, the v7 reply codec round-trips frames
//! verbatim, a deep stack is capped at `Threw::MAX_FRAMES`, `err()` stays
//! `Class: message`, and an empty-frames `Threw` remains back-compatible.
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
fn c19_threw_trace_all_cases_green() {
    let stdout = run_stage("tests/c19_threw_trace.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C19 Threw-trace stage reported failures:\n{stdout}",
    );
}
