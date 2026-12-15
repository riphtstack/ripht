//! A `ripht` built without its default `console` feature has no `"console"` endpoint.
//!
//! Run by `cargo test -p ripht-cli --no-default-features`; the endpoint exists only on Linux and macOS.

#![cfg(all(
    not(feature = "console"),
    any(target_os = "linux", target_os = "macos")
))]

mod support;

use std::fs;
use std::process::Stdio;

use serde_json::Value;
use support::isolated_command;

#[test]
fn ripht_without_the_console_feature_has_no_console_endpoint() {
    let app = tempfile::tempdir().expect("temporary application directory");
    let script = app.path().join("main.php");
    fs::write(
        &script,
        "<?php echo json_encode(ripht_duplex_open('console'));",
    )
    .expect("write main.php");

    let output = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &app.path().join(".ripht-test-home"),
    )
    .arg("run")
    .arg(&script)
    .stdin(Stdio::null())
    .output()
    .expect("ripht run starts");

    assert!(output.status.success(), "ripht run failed: {output:?}");
    let open: Value = serde_json::from_slice(&output.stdout).expect("stdout is JSON");
    assert_eq!(open["kind"], "refused", "the open is refused: {open}");
    assert_eq!(open["reason"], "unknown_endpoint");
}
