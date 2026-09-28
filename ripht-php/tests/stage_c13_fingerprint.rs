//! C13 stage gate: the operation fingerprint (P4 #7) — a per-message HMAC MAC on a
//! projected wire. Forge (absent/wrong fp), tamper (arg or caps), replay-with-different
//! -args, an uncanonicalizable body, and a missing secret all REFUSE at
//! `Registry::rehydrate` before construction; an untampered wire rehydrates. Drives the
//! PHP stage script through the `run_php` host binary and asserts every case reported
//! green.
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
fn c13_fingerprint_forge_tamper_replay_all_refuse() {
    let stdout = run_stage("tests/c13_fingerprint.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C13 fingerprint stage reported failures:\n{stdout}",
    );
}
