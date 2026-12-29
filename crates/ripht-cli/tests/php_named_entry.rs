//! `ripht` named `php`: a symlink called `php` (or `php8.5`) takes php-cli's
//! arguments directly, and `PHP_BINARY` names a path that runs `ripht` as php
//! again, so tools that re-run PHP (Composer's `@php`, PHPUnit's separate
//! processes) stay on it. `ripht setup --bin DIR` makes the symlink.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use support::{external_tool, isolated_command, stock_php, without_repeat};

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn run(binary: &Path, args: &[&str], cwd: &Path) -> Output {
    isolated_command(binary, &cwd.join(".ripht-test-home"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .expect("the command runs")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{output:?}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("UTF-8 output")
}

fn link(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    std::os::unix::fs::symlink(ripht(), &path).expect("symlink");
    path
}

#[test]
fn a_php_named_symlink_takes_php_cli_arguments() {
    let directory = tempfile::tempdir().expect("directory");
    for name in ["php", "php8.5", "php85"] {
        let php = link(directory.path(), name);
        assert_eq!(
            stdout(&run(
                &php,
                &[
                    "-d",
                    "precision=3",
                    "-r",
                    r#"echo PHP_BINARY, "|", ini_get("precision");"#
                ],
                directory.path(),
            )),
            format!("{}|3", php.display())
        );
        assert_eq!(
            stdout(&run(&php, &["-v"], directory.path())),
            stdout(&run(&ripht(), &["run", "-v"], directory.path()))
        );
    }

    // Usage names the command as invoked, as php's does.
    let php = directory.path().join("php");
    let usage = stdout(&run(&php, &["-h"], directory.path()));
    assert!(usage.starts_with("Usage: php [options]"), "{usage}");
    assert!(!usage.contains("ripht"), "{usage}");

    // A tool merely named like php stays ripht.
    let phpunit = link(directory.path(), "phpunit");
    let refused = run(&phpunit, &["-r", "echo 1;"], directory.path());
    assert_eq!(refused.status.code(), Some(2));
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unexpected argument '-r'"));
}

#[test]
fn php_binary_runs_ripht_as_php_again() {
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    let rerun = r#"passthru(escapeshellarg(PHP_BINARY) . " -r " . escapeshellarg("echo 6 * 7;"));"#;
    assert_eq!(stdout(&run(&php, &["-r", rerun], directory.path())), "42");

    // `ripht run` names a sibling `php` that resolves to it.
    let ripht = link(directory.path(), "ripht");
    assert_eq!(
        stdout(&run(
            &ripht,
            &["run", "-r", "echo PHP_BINARY;"],
            directory.path()
        )),
        php.display().to_string()
    );
    assert_eq!(
        stdout(&run(&ripht, &["run", "-r", rerun], directory.path())),
        "42"
    );
}

#[test]
fn a_hard_linked_php_beside_ripht_is_php_binary() {
    let directory = tempfile::tempdir().expect("directory");
    let copied = directory.path().join("ripht");
    let php = directory.path().join("php");
    std::fs::copy(ripht(), &copied).expect("copy ripht");
    std::fs::hard_link(&copied, &php).expect("link php");

    assert_eq!(
        stdout(&run(
            &copied,
            &["run", "-r", "echo PHP_BINARY;"],
            directory.path()
        )),
        php.to_str().expect("UTF-8 path")
    );
}

#[test]
fn another_php_beside_ripht_is_not_php_binary() {
    let directory = tempfile::tempdir().expect("directory");
    let ripht = link(directory.path(), "ripht");
    std::fs::copy("/bin/sh", directory.path().join("php")).expect("another php");

    let named = stdout(&run(
        &ripht,
        &["run", "-r", "echo PHP_BINARY;"],
        directory.path(),
    ));
    assert_eq!(
        std::fs::canonicalize(named).expect("PHP_BINARY exists"),
        std::fs::canonicalize(self::ripht()).expect("ripht resolves")
    );
}

#[test]
fn setup_makes_the_symlink_once_and_keeps_other_files() {
    let directory = tempfile::tempdir().expect("directory");
    let target = directory.path().join("bin");
    std::fs::create_dir(&target).expect("bin");
    let target = target.to_str().expect("UTF-8 path");

    let php = Path::new(target).join("php");
    let mut links = Vec::new();
    for created in [true, false] {
        let output = run(
            &ripht(),
            &["setup", "--json", "--bin", target],
            directory.path(),
        );
        let setup: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("JSON");
        assert_eq!(setup["data"]["created"], created);
        assert_eq!(
            std::fs::canonicalize(&php).expect("the link resolves"),
            std::fs::canonicalize(ripht()).expect("ripht resolves")
        );
        let link = std::fs::symlink_metadata(&php).expect("php");
        assert!(link.is_symlink());
        links.push((link.ino(), link.ctime_nsec()));
    }
    assert_eq!(links[0], links[1], "the second run left the link alone");

    let other = directory.path().join("other");
    std::fs::create_dir(&other).expect("other");
    std::fs::write(other.join("php"), "kept").expect("write php");
    let refused = run(
        &ripht(),
        &["setup", "--bin", other.to_str().expect("UTF-8 path")],
        directory.path(),
    );
    assert!(!refused.status.success());
    assert_eq!(
        std::fs::read_to_string(other.join("php")).expect("php"),
        "kept"
    );
}

/// Composer runs `@php` scripts with `PHP_BINARY`. Runs where a `composer` is
/// on `PATH` or named by `RIPHT_COMPOSER`.
#[test]
fn composer_runs_php_scripts_on_ripht() {
    let Some(composer) = external_tool("RIPHT_COMPOSER", "composer") else {
        return;
    };
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    let project = directory.path().join("project");
    std::fs::create_dir(&project).expect("project");
    std::fs::write(
        project.join("composer.json"),
        r#"{"scripts": {"probe": "@php -r \"echo PHP_BINARY, '|', PHP_SAPI;\""}}"#,
    )
    .expect("composer.json");

    let output = isolated_command(&php, &directory.path().join(".ripht-test-home"))
        .arg(&composer)
        .args(["run-script", "probe", "--no-interaction"])
        .env("COMPOSER_HOME", directory.path().join("composer-home"))
        .env("COMPOSER_NO_AUDIT", "1")
        .current_dir(&project)
        .stdin(Stdio::null())
        .output()
        .expect("composer runs");

    assert_eq!(stdout(&output), format!("{}|cli", php.display()));
}

/// PHPUnit runs `#[RunInSeparateProcess]` tests with `PHP_BINARY`. Runs where
/// `RIPHT_PHPUNIT` names a `phpunit.phar` or a `phpunit` is on `PATH`.
#[test]
fn phpunit_runs_separate_process_tests_on_ripht() {
    let Some(phpunit) = external_tool("RIPHT_PHPUNIT", "phpunit") else {
        return;
    };
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phpunit/SeparateTest.php"),
        directory.path().join("SeparateTest.php"),
    )
    .expect("test file");

    let output = isolated_command(&php, &directory.path().join(".ripht-test-home"))
        .arg(&phpunit)
        .args([
            "--no-configuration",
            "--do-not-cache-result",
            "SeparateTest.php",
        ])
        .env("RIPHT_EXPECTED_BINARY", &php)
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("phpunit runs");

    let report = stdout(&output);
    assert!(report.contains("OK (2 tests, 3 assertions)"), "{report}");
}

#[test]
fn php_takes_no_project_file() {
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    let args = ["--config=ripht.toml", "-r", "echo 1;"];

    let output = run(&php, &args, directory.path());
    let mut stock = run(&stock_php(), &args, directory.path());
    stock.stdout = without_repeat(stock.stdout).into_bytes();

    assert_eq!(output, stock);
}

#[test]
fn setup_reports_json_and_refuses_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let directory = support::tempdir().expect("directory");
    let target = directory.path().to_str().expect("UTF-8 path");
    let json = stdout(&run(
        &ripht(),
        &["setup", "--json", "--bin", target],
        directory.path(),
    ));
    let response: serde_json::Value = serde_json::from_str(&json).expect("JSON");
    assert_eq!(response["command"], "setup");
    assert_eq!(response["data"]["created"], true);
    assert_eq!(
        response["data"]["link"],
        directory.path().join("php").to_str().unwrap()
    );

    let locked = directory.path().join("locked");
    std::fs::create_dir(&locked).expect("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let output = run(
        &ripht(),
        &["setup", "--bin", locked.to_str().unwrap()],
        directory.path(),
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("could not read"),
        "{output:?}"
    );
}

/// opcache's preload runs inside engine startup and compiles against the
/// final `PHP_BINARY`.
#[test]
fn preloaded_code_sees_the_php_binary_requests_see() {
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    let preload = directory.path().join("preload.php");
    std::fs::write(
        &preload,
        "<?php function preloaded_binary() { return PHP_BINARY; } class PreloadedBinary { const PATH = PHP_BINARY; }",
    )
    .expect("preload.php");
    let preload = format!("opcache.preload={}", preload.display());
    let output = run(
        &php,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            &preload,
            "-r",
            r#"echo preloaded_binary() === PHP_BINARY && PreloadedBinary::PATH === PHP_BINARY ? "same" : "diff";"#,
        ],
        directory.path(),
    );
    assert_eq!(stdout(&output), "same");
}

/// A bare `php` is found on `PATH` as php finds itself: past a `php` that is
/// not executable, with usage naming it `php`.
#[test]
fn a_bare_php_name_is_found_on_path_past_a_file_that_does_not_run() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("directory");
    let shadow = directory.path().join("shadow");
    let bin = directory.path().join("bin");
    std::fs::create_dir(&shadow).expect("shadow");
    std::fs::create_dir(&bin).expect("bin");
    std::fs::write(shadow.join("php8.5"), "not a program").expect("shadow php");
    std::fs::set_permissions(
        shadow.join("php8.5"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("chmod");
    let php = link(&bin, "php8.5");
    let path = std::env::join_paths([shadow.as_path(), bin.as_path()]).expect("PATH");

    let bare = |args: &[&str]| {
        isolated_command("php8.5", &directory.path().join(".ripht-test-home"))
            .args(args)
            .env("PATH", &path)
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .output()
            .expect("php8.5 runs from PATH")
    };
    assert_eq!(
        stdout(&bare(&["-r", "echo PHP_BINARY;"])),
        php.display().to_string()
    );
    assert!(stdout(&bare(&["-h"])).starts_with("Usage: php [options]"));
}

#[test]
fn an_upper_case_php_name_is_php() {
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "PHP");
    assert_eq!(
        stdout(&run(&php, &["-r", "echo 7;"], directory.path())),
        "7"
    );
}

/// Ripht's trace options belong to `ripht run`; php refuses them as unknown.
#[test]
fn ripht_trace_options_are_unknown_under_a_php_name() {
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    let args = ["--trace", "App\\*", "-r", "echo 1;"];
    let ripht = run(&php, &args, directory.path());
    let stock = run(&stock_php(), &args, directory.path());
    assert_eq!(
        String::from_utf8_lossy(&ripht.stdout),
        without_repeat(stock.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&ripht.stderr),
        String::from_utf8_lossy(&stock.stderr)
    );
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn setup_keeps_a_php_link_whose_target_is_gone_and_says_so() {
    let directory = tempfile::tempdir().expect("directory");
    let php = directory.path().join("php");
    let existing = directory.path().join("unmanaged/php");
    std::os::unix::fs::symlink(&existing, &php).expect("dangling");
    let output = run(
        &ripht(),
        &["setup", "--bin", directory.path().to_str().unwrap()],
        directory.path(),
    );
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "error: '{}' links to '{}', which does not exist. Delete that link or choose a directory with --bin.\n",
            php.display(),
            existing.display()
        )
    );
    assert_eq!(std::fs::read_link(php).unwrap(), existing);
}

/// An application's `[php.ini]` applies to its served and in-process requests,
/// never to `php` or `ripht run` in the same directory.
#[test]
fn php_and_ripht_run_ignore_an_applications_php_ini() {
    let directory = tempfile::tempdir().expect("directory");
    std::fs::write(
        directory.path().join("ripht.toml"),
        "[php.ini]\nmemory_limit = \"64M\"\n",
    )
    .expect("ripht.toml");
    let php = link(directory.path(), "php");
    let code = "echo ini_get('memory_limit');";

    assert_eq!(
        stdout(&run(&php, &["-n", "-r", code], directory.path())),
        "128M"
    );
    assert_eq!(
        stdout(&run(&ripht(), &["run", "-n", "-r", code], directory.path())),
        "128M"
    );
}
