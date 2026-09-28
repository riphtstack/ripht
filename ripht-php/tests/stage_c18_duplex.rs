//! C18 (#2) stage gate: the general bidirectional duplex channel — a persistent
//! PHP<->Rust channel over one reactor handle to a NAMED Rust endpoint, two independent
//! framed streams multiplexed on the single-owner loop. Drives the PHP stage script
//! through the `run_php` host binary (which registers `ripht_duplex_open` and the `echo`
//! test endpoint) and asserts every case reported green: bidirectional emit/ack + event
//! flow, coalesce-latest dropping stale, lossless delivering all N, NO head-of-line
//! blocking (inbound flows while outbound is backed up), no busy-wake over idle, and
//! observable close (the endpoint sees EOF and writes its cleanup marker).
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
fn c18_duplex_all_cases_green() {
    let stdout = run_stage("tests/c18_duplex.php");
    assert!(
        stdout.contains("\"ok\": true"),
        "C18 duplex stage reported failures:\n{stdout}",
    );
}
