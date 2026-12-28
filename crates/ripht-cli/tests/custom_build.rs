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
fn a_cargo_that_fails_its_version_check_is_named_before_building() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    let bin = fake_build_tools(root, "exit 3");
    let output = ripht(root)
        .args(["build", "craft.yml", "--spc", "bin/spc.phar", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error"]["code"], "cargo_version_unavailable");
    let cargo = bin.join("cargo");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&*cargo.to_string_lossy()),
        "{report}"
    );
    assert!(!root.join("home/builds").exists());
}

#[test]
fn an_old_cargo_is_named_with_the_version_it_reported() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    fake_build_tools(root, "echo 'cargo 1.10.0'");
    let output = ripht(root)
        .args(["build", "craft.yml", "--spc", "bin/spc.phar", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error"]["code"], "cargo_version_unsupported");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("reported 'cargo 1.10.0'."),
        "{report}"
    );
}

#[test]
fn standalone_spc_reports_its_version_and_checkout_setup() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    fake_build_tools(root, "echo 'cargo 1.96.0'");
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
            .contains("static-php-cli 3.0.0")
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

#[test]
fn an_older_checkout_is_updated_in_place_with_the_same_build_options() {
    let fixture = tempfile::tempdir().unwrap();
    let root = &fixture.path().canonicalize().unwrap();
    fs::write(root.join("my craft.yml"), "php-version: 8.5.14\n").unwrap();
    fs::create_dir_all(root.join("static-php-cli/.git")).unwrap();
    fs::create_dir(root.join("app")).unwrap();
    fs::write(root.join("app/ripht.toml"), "").unwrap();
    let bin = fake_build_tools(root, "echo 'cargo 1.96.0'");
    let found = "1".repeat(40);
    write_script(&bin.join("git"), &format!("echo {found}"));
    let output = ripht(root)
        .args([
            "--config",
            "app/ripht.toml",
            "build",
            "my craft.yml",
            "--json",
        ])
        .args(["--spc", "static-php-cli", "--name", "nightly"])
        .args(["--no-iconv-overlay", "--build-store", "php builds"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let checkout = root.join("static-php-cli");
    let commit = ripht_build::static_php_cli::source_commit();
    assert_eq!(report["error"]["code"], "spc_source_invalid", "{report}");
    assert_eq!(
        report["error"]["message"],
        format!(
            "The static-php-cli checkout at '{}' is at commit {found}. Ripht builds PHP with commit {commit}.",
            checkout.display()
        )
    );

    for tool in ["git", "composer", "ripht"] {
        write_script(
            &bin.join(tool),
            &format!("printf '%s|' {tool} \"$@\" >> calls; echo >> calls"),
        );
    }
    let next: Vec<String> = serde_json::from_value(report["error"]["next"].clone()).unwrap();
    assert!(
        Command::new("/bin/sh")
            .args(&next[1..])
            .current_dir(root)
            .env("PATH", &bin)
            .status()
            .unwrap()
            .success()
    );
    let checkout = checkout.display();
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        format!(
            "git|-C|{checkout}|fetch|--|https://github.com/crazywhalecc/static-php-cli.git|{commit}|\n\
             git|-C|{checkout}|checkout|{commit}|\n\
             composer|--working-dir|{checkout}|install|--no-dev|\n\
             ripht|build|--spc|{checkout}|--config|app/ripht.toml|--name|nightly|--build-store|php builds|--no-iconv-overlay|--|my craft.yml|\n"
        )
    );
}

#[test]
fn a_checkout_git_refuses_to_read_shows_what_git_says() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let git = with_real_git(root);
    git(&["init", "--quiet", "static-php-cli"]);
    let output = ripht(root)
        .args(["build", "craft.yml", "--spc", "static-php-cli", "--json"])
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = &report["error"];
    assert_eq!(error["code"], "spc_source_invalid", "{report}");
    assert_eq!(error["source"], "git");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("Git couldn't read the static-php-cli checkout at '"),
        "{report}"
    );
    assert!(
        error["detail"].as_str().unwrap().contains("safe.directory"),
        "{report}"
    );
    assert!(error["next"].is_null(), "{report}");
}

#[test]
fn a_repository_around_the_directory_is_not_taken_for_the_checkout() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let git = with_real_git(root);
    git(&["init", "--quiet"]);
    git(&[
        "-c",
        "user.name=Ana Ames",
        "-c",
        "user.email=ana@example.com",
        "commit",
        "--quiet",
        "--allow-empty",
        "--message=app",
    ]);
    fs::create_dir_all(root.join("static-php-cli/.git")).unwrap();
    let output = ripht(root)
        .args(["build", "craft.yml", "--spc", "static-php-cli", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("is not a static-php-cli source checkout."),
        "{report}"
    );
}

/// Writes a craft file and the build tools to `root`, and returns a call to the
/// Git on the test's own `PATH`, which `ripht` uses too.
fn with_real_git(root: &Path) -> impl Fn(&[&str]) {
    fs::write(root.join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    let bin = fake_build_tools(root, "echo 'cargo 1.96.0'");
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("git"))
        .find(|file| file.is_file())
        .unwrap();
    write_script(
        &bin.join("git"),
        &format!("exec '{}' \"$@\"", git.display()),
    );

    move |arguments| {
        let status = Command::new(bin.join("git"))
            .args(arguments)
            .current_dir(bin.parent().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
    }
}

fn write_script(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Puts a Cargo running `cargo`, a failing compiler and Git, and a StaticPHP 3.0.0
/// `spc.phar` in `root/bin`, the only directory on the test's `PATH`.
fn fake_build_tools(root: &Path, cargo: &str) -> std::path::PathBuf {
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let compiler = if cfg!(target_os = "macos") {
        "xcrun"
    } else {
        "gcc"
    };
    for (name, script) in [
        ("cargo", cargo),
        (compiler, "exit 1"),
        ("git", "exit 1"),
        ("spc.phar", "echo 'StaticPHP 3.0.0'"),
    ] {
        write_script(&bin.join(name), script);
    }
    bin
}
