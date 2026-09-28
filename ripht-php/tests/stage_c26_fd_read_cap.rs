//! C26 (R2, M1) stage gate: `ripht_fd_read` allocates at most `READ_CAP` whatever `max`
//! the caller passes. Drives the PHP stage script through the `run_php` host binary: a
//! read of `PHP_INT_MAX` on a handle with a few bytes pending returns exactly those bytes
//! instead of attempting a `PHP_INT_MAX`-byte allocation.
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
fn c26_fd_read_cap_all_green() {
    let stdout = run_stage("tests/c26_fd_read_cap.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C26 fd_read cap stage reported failures:\n{stdout}",
    );
}
