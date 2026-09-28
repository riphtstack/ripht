//! C23 stage gate: the boot-frozen endpoint registry, seen from PHP. Drives the PHP stage
//! script through the `run_php` host binary (which contributes the `echo` endpoint and
//! freezes the set before its fork-child branch) and asserts every case reported green:
//! a contributed endpoint opens and round-trips a frame from the root scope, from a spawned
//! child scope, and from a `ripht_process_run` fork child, and an unregistered name comes
//! back as the `unknown_endpoint` refusal value.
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
fn c23_endpoint_registry_all_cases_green() {
    let stdout = run_stage("tests/c23_endpoint_registry.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C23 endpoint registry stage reported failures:\n{stdout}",
    );
}
