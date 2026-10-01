//! Drives the `test-host` binary the way the ripht-php test scripts do: a PHP script
//! path, `KEY=VALUE` environment pairs, and the optional `--no-fp-secret` flag.
//!
//! `output()` gives the child a null stdin and piped stdout and stderr, so it never
//! has a terminal, even when `cargo test` runs from one.
//!
//! Run serially: `cargo test -p ripht-php-test-host -- --test-threads=1`.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn run(script: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_test-host"))
        .arg(fixture(script))
        .args(arguments)
        .output()
        .expect("spawn test-host")
}

/// The script's JSON body, after checking the host exited zero.
fn json_body(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "test-host exited {:?}\nstdout={stdout}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
    );

    serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{error}: {stdout}"))
}

#[test]
fn echo_endpoint_answers_rdy() {
    let body = json_body(&run("echo_rdy.php", &[]));

    assert_eq!(body["reply"], "RDY", "{body}");
}

#[test]
fn no_fp_secret_flag_leaves_minting_unavailable() {
    let refused = json_body(&run(
        "fingerprint_mint.php",
        &["RIPHT_TEST_FIRST=1", "--no-fp-secret"],
    ));
    let minted = json_body(&run("fingerprint_mint.php", &[]));

    assert_eq!(refused["kind"], "refused", "{refused}");
    assert_eq!(refused["reason"], "secret_unavailable", "{refused}");
    assert_eq!(minted["ok"], true, "{minted}");
    assert!(minted["fp"].is_string(), "{minted}");
}

#[test]
fn key_value_args_reach_getenv() {
    let body = json_body(&run(
        "env.php",
        &[
            "RIPHT_TEST_FIRST=one",
            "--no-fp-secret",
            "RIPHT_TEST_SECOND=two=three",
        ],
    ));

    assert_eq!(body["first"], "one", "{body}");
    assert_eq!(body["second"], "two=three", "{body}");
}
