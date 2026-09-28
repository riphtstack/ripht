//! Example-suite gate: every example under `php/examples/` runs green through the
//! host and prints its expected result marker. The examples are the fleshed-out,
//! non-Consumer demonstration of the whole surface; this keeps them working.
//!
//! Run serially with the rest of the suite: `cargo test -- --test-threads=1`.

use std::path::PathBuf;
use std::process::Command;

/// Runs an example under `php/examples/` via the host binary; returns its stdout,
/// asserting a clean exit.
fn run_example(name: &str) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("php")
        .join("examples")
        .join(name);
    let output = Command::new(env!("CARGO_BIN_EXE_run_php"))
        .arg(&script)
        .output()
        .expect("spawn run_php host");
    assert!(
        output.status.success(),
        "example {name} exited non-zero: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("example stdout is utf8")
}

#[test]
fn every_example_runs_green() {
    // (script, a marker its result must contain)
    let examples = [
        ("plain_app.php", "\"sources\""),
        ("streaming.php", "\"streamed_count\""),
        ("worker_pool.php", "\"refused\""),
        ("supervision.php", "cancelled:Deadline"),
        ("capabilities.php", "Good day, Grace."),
        ("remote_call.php", "PONG:PING"),
        ("interop.php", "amp-coroutine-ran"),
        ("config_resolution.php", "\"secret_masked\""),
    ];
    for (script, marker) in examples {
        let stdout = run_example(script);
        assert!(
            stdout.contains(marker),
            "example {script} did not produce its marker {marker:?}:\n{stdout}",
        );
    }
}
