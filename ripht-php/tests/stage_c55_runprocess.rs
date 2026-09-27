//! C5.5 stage gate: Context::runProcess — real cross-process execution of a
//! Runnable (fork, Registry-gated rehydration far-side, Completion projected
//! back, Refused when ungranted, calling fiber parks). Drives the PHP stage
//! script through the `run_php` host binary and asserts every case reported green.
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
fn c55_runprocess_all_cases_green() {
    let stdout = run_stage("tests/c55_runprocess.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C5.5 runProcess stage reported failures:\n{stdout}",
    );
}
