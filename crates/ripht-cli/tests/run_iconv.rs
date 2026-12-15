//! iconv under `ripht run`: php-cli's conversions, through the platform's own
//! iconv rather than a bundled GNU libiconv.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::isolated_command;

fn run(args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("temporary home");

    isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .arg("run")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("ripht run starts")
}

#[test]
fn iconv_round_trips_through_every_charset_php_cli_converts() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/iconv_round_trip.php");
    let output = run(&[fixture.to_str().expect("UTF-8 path")]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{printed}{output:?}");
    assert!(
        !printed.is_empty() && printed.lines().all(|line| line.starts_with("PASS ")),
        "{printed}"
    );
}

#[test]
fn iconv_is_the_system_iconv() {
    if cfg!(target_os = "macos") {
        let libraries = Command::new("otool")
            .arg("-L")
            .arg(env!("CARGO_BIN_EXE_ripht"))
            .output()
            .expect("otool runs");
        let libraries = String::from_utf8_lossy(&libraries.stdout);
        assert!(
            libraries.contains("/usr/lib/libiconv.2.dylib"),
            "{libraries}"
        );
        return;
    }
    let output = run(&["-r", "echo ICONV_IMPL;"]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "glibc",
        "{output:?}"
    );
}
