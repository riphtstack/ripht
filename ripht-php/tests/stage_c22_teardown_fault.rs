//! C22 stage gate: the teardown-fault diagnostic sink. A throwing `onReap` hook is
//! never rethrown (teardown must complete), but its fault is now RECORDED to the
//! Runtime's `onTeardownFault` sink as a `FaultSnapshot` value instead of being
//! silently dropped. Regression guard for the record-don't-drop inconsistency where
//! `reap()` swallowed a throwing teardown hook at the mechanism level. Drives the PHP
//! stage script through the `run_php` host binary and asserts every case reported green.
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
fn c22_teardown_fault_records_to_sink() {
    let stdout = run_stage("tests/c22_teardown_fault.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C22 teardown-fault stage reported failures:\n{stdout}",
    );
}
