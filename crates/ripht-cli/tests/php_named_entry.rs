//! `ripht` named `php`: a symlink called `php` (or `php8.5`) takes php-cli's
//! arguments directly, and `PHP_BINARY` names a path that runs `ripht` as php
//! again, so tools that re-run PHP (Composer's `@php`, PHPUnit's separate
//! processes) stay on it. `ripht runtime link-php DIR` makes the symlink.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn run(binary: &Path, args: &[&str], cwd: &Path) -> Output {
    Command::new(binary)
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
fn link_php_makes_the_symlink_once_and_keeps_other_files() {
    let directory = tempfile::tempdir().expect("directory");
    let target = directory.path().join("bin");
    std::fs::create_dir(&target).expect("bin");
    let target = target.to_str().expect("UTF-8 path");

    for _ in 0..2 {
        let output = run(&ripht(), &["runtime", "link-php", target], directory.path());
        stdout(&output);
        let php = Path::new(target).join("php");
        assert_eq!(
            std::fs::canonicalize(&php).expect("the link resolves"),
            std::fs::canonicalize(ripht()).expect("ripht resolves")
        );
        assert!(
            std::fs::symlink_metadata(&php)
                .expect("php")
                .file_type()
                .is_symlink()
        );
    }

    let other = directory.path().join("other");
    std::fs::create_dir(&other).expect("other");
    std::fs::write(other.join("php"), "kept").expect("write php");
    let refused = run(
        &ripht(),
        &["runtime", "link-php", other.to_str().expect("UTF-8 path")],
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
    let Some(composer) = tool("RIPHT_COMPOSER", "composer") else {
        eprintln!("composer_runs_php_scripts_on_ripht: no composer found, not run");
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

    let output = Command::new(&php)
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
/// `RIPHT_PHPUNIT` names a `phpunit.phar`.
#[test]
fn phpunit_runs_separate_process_tests_on_ripht() {
    let Some(phpunit) = std::env::var_os("RIPHT_PHPUNIT").map(PathBuf::from) else {
        eprintln!("phpunit_runs_separate_process_tests_on_ripht: RIPHT_PHPUNIT unset, not run");
        return;
    };
    let directory = tempfile::tempdir().expect("directory");
    let php = link(directory.path(), "php");
    std::fs::write(
        directory.path().join("SeparateTest.php"),
        r#"<?php
use PHPUnit\Framework\Attributes\RunInSeparateProcess;
use PHPUnit\Framework\TestCase;

final class SeparateTest extends TestCase
{
    #[RunInSeparateProcess]
    public function testRunsInAChild(): void
    {
        $this->assertSame(PHP_BINARY, getenv('RIPHT_EXPECTED_BINARY'));
    }

    #[RunInSeparateProcess]
    public function testChildrenDoNotShareState(): void
    {
        $this->assertFalse(defined('RIPHT_SEPARATE_PROBE'));
        define('RIPHT_SEPARATE_PROBE', true);
    }
}
"#,
    )
    .expect("test file");

    let output = Command::new(&php)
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
    assert!(report.contains("OK (2 tests, 2 assertions)"), "{report}");
}

fn tool(variable: &str, name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(variable) {
        return Some(PathBuf::from(path));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(OsStr::new(name)))
        .find(|candidate| candidate.is_file())
}

/// Ripht's `--config` belongs to application commands: `ripht run` explains
/// that, in either spelling and before `run`, while `php` reads it as php does.
#[test]
fn ripht_config_is_refused_by_ripht_run_and_left_to_php_under_a_php_name() {
    let directory = tempfile::tempdir().expect("directory");
    let explanation = "Ripht --config applies to application commands";
    for args in [
        &["run", "--config", "ripht.toml", "-r", "echo 1;"][..],
        &["run", "--config=ripht.toml", "-r", "echo 1;"],
        &["--config", "ripht.toml", "run", "-r", "echo 1;"],
    ] {
        let output = run(&ripht(), args, directory.path());
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(explanation),
            "{args:?}: {output:?}"
        );
    }

    let php = link(directory.path(), "php");
    let output = run(
        &php,
        &["--config=ripht.toml", "-r", "echo 1;"],
        directory.path(),
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(explanation),
        "{output:?}"
    );
}

#[test]
fn link_php_reports_json_and_refuses_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().expect("directory");
    let target = directory.path().to_str().expect("UTF-8 path");
    let json = stdout(&run(
        &ripht(),
        &["runtime", "link-php", "--json", target],
        directory.path(),
    ));
    let response: serde_json::Value = serde_json::from_str(&json).expect("JSON");
    assert_eq!(response["command"], "runtime.link_php");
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
        &["runtime", "link-php", locked.to_str().unwrap()],
        directory.path(),
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot read"),
        "{output:?}"
    );
}

fn stock_php() -> PathBuf {
    std::env::var_os("RIPHT_STOCK_PHP")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("RIPHT_PHP_SAPI_PREFIX")
                .map(|prefix| PathBuf::from(prefix).join("bin/php"))
        })
        .expect("RIPHT_STOCK_PHP or RIPHT_PHP_SAPI_PREFIX names a stock php")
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
        Command::new("php8.5")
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
        String::from_utf8_lossy(&stock.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&ripht.stderr),
        String::from_utf8_lossy(&stock.stderr)
    );
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn link_php_replaces_a_dangling_link() {
    let directory = tempfile::tempdir().expect("directory");
    let php = directory.path().join("php");
    std::os::unix::fs::symlink(directory.path().join("removed/ripht"), &php).expect("dangling");
    stdout(&run(
        &ripht(),
        &["runtime", "link-php", directory.path().to_str().unwrap()],
        directory.path(),
    ));
    assert_eq!(
        std::fs::canonicalize(&php).expect("the link resolves"),
        std::fs::canonicalize(ripht()).expect("ripht resolves")
    );
}
