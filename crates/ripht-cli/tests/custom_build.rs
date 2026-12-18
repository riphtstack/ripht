#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use support::isolated_command;

fn ripht(root: &Path) -> Command {
    let mut command = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"));
    command
        .current_dir(root)
        .env("RIPHT_PHP_BUILD", "builtin")
        .env("RIPHT_STRICT_ERRORS", "1")
        .env("PATH", root.join("bin"));
    command
}

#[test]
fn names_unsupported_craft_settings_before_installing_anything() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(
        root.join("craft.yml"),
        "php-version: 8.5.14\nbuild-options: {enable-zts: true}\n",
    )
    .unwrap();
    let output = ripht(root)
        .args(["build", "craft.yml", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["command"], "build");
    assert_eq!(report["error"]["code"], "craft_invalid");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("enable-zts")
    );
    assert!(!root.join("home").exists());
}

#[test]
fn missing_cargo_is_reported_before_building_or_downloading() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(
        root.join("craft.yml"),
        "php-version: 8.5.14\nextensions: [iconv]\n",
    )
    .unwrap();
    assert!(
        ripht(root)
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success()
    );
    let start = std::time::Instant::now();
    let output = ripht(root)
        .args(["build", "craft.yml", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error"]["code"], "cargo_missing");
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
    assert!(!root.join("home").exists());
}

#[test]
fn standalone_spc_reports_its_version_and_checkout_setup() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let compiler = if cfg!(target_os = "macos") {
        "xcrun"
    } else {
        "gcc"
    };
    for (name, script) in [
        ("cargo", "echo 'cargo 1.96.0'"),
        (compiler, "exit 1"),
        ("git", "exit 1"),
        ("spc.phar", "echo 'StaticPHP 3.0.0'"),
    ] {
        let file = bin.join(name);
        fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = ripht(root)
        .args(["build", "craft.yml", "--spc", "bin/spc.phar", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error"]["code"], "spc_source_invalid");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("StaticPHP 3.0.0")
    );
    assert_eq!(report["error"]["next"][0], "sh");
    assert!(
        report["error"]["next"][2]
            .as_str()
            .unwrap()
            .contains("composer --working-dir")
    );
    assert!(!root.join("home/builds").exists());
}
