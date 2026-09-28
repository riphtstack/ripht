//! C24 stage gate: a test-only host contributes the console's session handler as the
//! `"console"` endpoint, and PHP drives it headless. Runs the PHP stage script through the
//! `run_php_console` example host (the `run_php` program with one extra contributor) and
//! asserts the script reported green: a valid config frame off a terminal is answered with
//! exactly one `terminal_unavailable` refusal frame, then EOF.
//!
//! Cargo sets no `CARGO_BIN_EXE_*` variable for an example, so the binary is found as a
//! sibling of `run_php`: `<target>/<profile>/examples/run_php_console`. An unfiltered
//! `cargo test -p ripht-php-host` builds every example before it runs the tests.
//!
//! Run serially with the rest of the suite: `cargo test -- --test-threads=1`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The example host that contributes `"console"`, beside the `run_php` binary.
fn console_host() -> PathBuf {
    let run_php = Path::new(env!("CARGO_BIN_EXE_run_php"));
    let host = run_php
        .parent()
        .expect("run_php has a parent directory")
        .join("examples")
        .join("run_php_console");

    assert!(
        host.is_file(),
        "\n\n!!! C24: the example host is missing: {}\n\
         !!! Build it with `cargo build -p ripht-php-host --example run_php_console`.\n\
         !!! The gate command is the UNFILTERED `cargo test -p ripht-php-host`, which builds\n\
         !!! every example; a filtered `--test` run does not.\n",
        host.display(),
    );

    host
}

#[test]
fn c24_console_endpoint_refuses_off_a_terminal() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = manifest.join("php/tests/c24_console_endpoint.php");
    let config = manifest.join("../crates/ripht-console/tests/fixtures/session-config.json");

    // `output()` pipes stdout and stderr and gives the child a null stdin, so fd 0 and
    // fd 1 are never terminals, even when `cargo test` runs from one. The console's
    // terminal check therefore always refuses here.
    let output = Command::new(console_host())
        .arg(&script)
        .arg(format!("RIPHT_C24_CONFIG={}", config.display()))
        .output()
        .expect("spawn run_php_console host");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "run_php_console exited non-zero: status={:?}\nstdout={stdout}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        stdout.contains("\"ok\": true"),
        "C24 console endpoint stage reported failures:\n{stdout}",
    );
}
