//! C1 stage gate: config root-boot wiring. `Runtime::run` invokes the comproot at boot to
//! build a base `Env` and runs `$main` under a scope carrying it — the root now mirrors a
//! fork child. The base facts come from the ONE shared `FactsBuilder`, so root-boot facts
//! and fork-crossing facts are identical field-for-field. A comproot-less Runtime still runs
//! `$main` bare with `carried()` null. Drives the PHP stage script through the `run_php` host
//! binary and asserts every case reported green.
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
fn c15_config_root_boot_all_cases_green() {
    let stdout = run_stage("tests/c15_config_root_boot.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C15 config-root-boot stage reported failures:\n{stdout}",
    );
}
