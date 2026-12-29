//! The help text snapshots describe the platforms that run every command; the
//! commands other platforms mark unavailable are pinned in `src/main.rs`.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use support::isolated_command;

fn assert_help(args: &[&str], expected: &str) {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .args(args)
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

#[test]
fn help_surfaces_are_stable() {
    assert_help(&["--help"], include_str!("snapshots/cli/root.txt"));
    assert_help(&["help", "run"], include_str!("snapshots/cli/run.txt"));
    assert_help(
        &["help", "composer"],
        include_str!("snapshots/cli/composer.txt"),
    );
    assert_help(&["serve", "-h"], include_str!("snapshots/cli/serve.txt"));
    assert_help(&["use", "-h"], include_str!("snapshots/cli/use.txt"));
    assert_help(&["builds", "-h"], include_str!("snapshots/cli/builds.txt"));
    assert_help(&["add", "-h"], include_str!("snapshots/cli/add.txt"));
    assert_help(&["remove", "-h"], include_str!("snapshots/cli/remove.txt"));
    assert_help(&["clean", "-h"], include_str!("snapshots/cli/clean.txt"));
    assert_help(&["setup", "-h"], include_str!("snapshots/cli/setup.txt"));
    assert_help(&["ext", "--help"], include_str!("snapshots/cli/ext.txt"));
    assert_help(
        &["ext", "list", "-h"],
        include_str!("snapshots/cli/ext-list.txt"),
    );
    assert_help(
        &["ext", "check", "-h"],
        include_str!("snapshots/cli/ext-check.txt"),
    );
    assert_help(&["doctor", "-h"], include_str!("snapshots/cli/doctor.txt"));
    assert_help(&["build", "-h"], include_str!("snapshots/cli/build.txt"));
    assert_help(&["app", "-h"], include_str!("snapshots/cli/app.txt"));
    assert_help(
        &["app", "pack", "-h"],
        include_str!("snapshots/cli/app-pack.txt"),
    );
    assert_help(
        &["app", "unpack", "-h"],
        include_str!("snapshots/cli/app-unpack.txt"),
    );
}

#[test]
fn build_store_flag_is_in_long_help_only() {
    for command in [
        &["serve"][..],
        &["doctor"][..],
        &["ext", "list"][..],
        &["ext", "check"][..],
        &["builds"][..],
    ] {
        for (flag, visible) in [("-h", false), ("--help", true)] {
            let home = tempfile::tempdir().unwrap();
            let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
                .args(command)
                .arg(flag)
                .output()
                .unwrap();

            assert!(output.status.success(), "{command:?} {flag}");
            assert_eq!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .contains("--build-store"),
                visible,
                "{command:?} {flag}"
            );
        }
    }
}

#[test]
fn bare_command_groups_show_the_commands_they_accept() {
    for (args, expected) in [
        (&[][..], "serve"),
        (&["app"][..], "pack    Package a PHP application directory"),
        (&["ext"][..], "check"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
            .args(args)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("Commands:"), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn usage_explains_typos_and_bad_values_without_debug() {
    for (args, fragments) in [
        (&["serv"][..], &["Did you mean", "serve"][..]),
        (
            &["serve", "--workerz", "2"][..],
            &["Did you mean '--workers'?", "next: ripht serve --help"][..],
        ),
        (
            &["--config", "doctor", "serve", "--workers", "abc"][..],
            &[
                "'abc'",
                "a whole number, 1 or higher",
                "next: ripht serve --help",
            ][..],
        ),
        (
            &["serve", "--log-format", "xml"][..],
            &["'xml'", "expected one of: auto, compact, json"][..],
        ),
        (
            &["serve", "--request-timeout", "0s"][..],
            &["'0s'", "a whole number above zero with ms, s, m, or h"][..],
        ),
        (
            &["serve", "--write-timeout", "0s"][..],
            &["'0s'", "a whole number above zero with ms, s, m, or h"][..],
        ),
        (
            &["serve", "--write-timeout", "30"][..],
            &["'30'", "a whole number above zero with ms, s, m, or h"][..],
        ),
        (
            &["serve", "--request-body-limit", "128MB"][..],
            &["'128MB'", "--request-body-limit", "or with K, M, or G"][..],
        ),
        (
            &["serve", "--max-connections", "0"][..],
            &["'0'", "--max-connections", "a whole number, 1 or higher"][..],
        ),
        (
            &["serve", "--request-body-limit", "1G"][..],
            &[
                "`--request-body-limit` must be 128M or less, not '1G'.",
                "next: ripht serve --help",
            ][..],
        ),
        (
            &["serve", "--response-buffer-limit", "134217729"][..],
            &["`--response-buffer-limit` must be 128M or less, not '134217729'."][..],
        ),
        (
            &["serve", "--workers", "4294967296"][..],
            &["`--workers` must be 4294967295 or less, not '4294967296'."][..],
        ),
        (
            &["serve", "--write-timeout", "1000001h"][..],
            &["`--write-timeout` must be 1000000h or less, not '1000001h'."][..],
        ),
        (
            &["serve", "--trusted-proxy", "10.0.0.0/33"][..],
            &["'10.0.0.0/33'", "--trusted-proxy", "IP address or network"][..],
        ),
        (
            &["serve", "--trusted-proxy-header", "Forwarded"][..],
            &["'Forwarded'", "expected one of: x-forwarded-for"][..],
        ),
        (
            &["serve", "--define", "=1G"][..],
            &["'=1G'", "name the INI directive: -d NAME=VALUE"][..],
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
            .args(args)
            .env_remove("RIPHT_DEBUG")
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        for fragment in fragments {
            assert!(stderr.contains(fragment), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn a_usage_error_in_json_mode_uses_the_problem_contract() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .args(["add", "--json"])
        .env_remove("RIPHT_DEBUG")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], "ripht.cli");
    assert_eq!(report["schema_version"], 3);
    assert_eq!(report["command"], "cli");
    assert_eq!(report["ok"], false);
    assert_eq!(report["error"]["code"], "usage_invalid");
    assert_eq!(report["error"]["source"], "ripht");
    assert_eq!(
        report["error"]["next"],
        serde_json::json!(["ripht", "add", "--help"])
    );
    assert!(report["error"]["detail"].is_null());
    assert!(report["error"]["phase"].is_null());
}

#[test]
fn a_usage_error_explains_the_problem_and_shows_the_next_command() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .arg("no-such-command")
        .env_remove("RIPHT_DEBUG")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("no-such-command"), "{stderr}");
    assert!(stderr.contains("next: ripht --help"), "{stderr}");
    assert!(!stderr.contains("Usage:"), "{stderr}");
}

#[test]
fn version_surface_is_stable() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .arg("--version")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "ripht 0.4.0-beta.14\n"
    );
}

#[test]
fn add_exposes_the_worker_flag_only_in_long_help() {
    for (flag, visible) in [("-h", false), ("--help", true)] {
        let home = tempfile::tempdir().unwrap();
        let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
            .args(["add", flag])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("--ripht"),
            visible
        );
    }
}
