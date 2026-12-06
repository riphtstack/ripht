//! The help text snapshots describe the platforms that run every command; the
//! commands other platforms mark unavailable are pinned in `src/main.rs`.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::process::Command;

fn assert_help(args: &[&str], expected: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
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
    assert_help(&["serve", "-h"], include_str!("snapshots/cli/serve.txt"));
    assert_help(
        &["runtime", "-h"],
        include_str!("snapshots/cli/runtime.txt"),
    );
    assert_help(
        &["runtime", "list", "-h"],
        include_str!("snapshots/cli/runtime-list.txt"),
    );
    assert_help(
        &["runtime", "link-php", "-h"],
        include_str!("snapshots/cli/runtime-link-php.txt"),
    );
    assert_help(
        &["runtime", "install", "-h"],
        include_str!("snapshots/cli/runtime-install.txt"),
    );
    assert_help(
        &["runtime", "build", "-h"],
        include_str!("snapshots/cli/runtime-build.txt"),
    );
    assert_help(
        &["runtime", "use", "-h"],
        include_str!("snapshots/cli/runtime-use.txt"),
    );
    assert_help(
        &["runtime", "show", "-h"],
        include_str!("snapshots/cli/runtime-show.txt"),
    );
    assert_help(
        &["runtime", "gc", "-h"],
        include_str!("snapshots/cli/runtime-gc.txt"),
    );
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
}

#[test]
fn runtime_store_flag_is_in_long_help_only() {
    for command in [
        &["serve"][..],
        &["doctor"][..],
        &["ext", "list"][..],
        &["ext", "check"][..],
        &["runtime", "list"][..],
    ] {
        for (flag, visible) in [("-h", false), ("--help", true)] {
            let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
                .args(command)
                .arg(flag)
                .output()
                .unwrap();

            assert!(output.status.success(), "{command:?} {flag}");
            assert_eq!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .contains("--runtime-store"),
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
        (&["app"][..], "unpack"),
        (&["ext"][..], "check"),
        (&["runtime"][..], "show"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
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
        (&["serv"][..], &["Did you mean 'serve'?"][..]),
        (
            &["serve", "--workerz", "2"][..],
            &["Did you mean '--workers'?", "next: ripht serve --help"][..],
        ),
        (
            &["--config", "doctor", "serve", "--workers", "abc"][..],
            &["'abc'", "invalid digit", "next: ripht serve --help"][..],
        ),
        (
            &["serve", "--log-format", "xml"][..],
            &["'xml'", "expected one of: auto, compact, json"][..],
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args(["runtime", "--json", "build"])
        .env_remove("RIPHT_DEBUG")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], "ripht.cli");
    assert_eq!(report["schema_version"], 2);
    assert_eq!(report["command"], "cli");
    assert_eq!(report["ok"], false);
    assert_eq!(report["error"]["code"], "usage_invalid");
    assert_eq!(report["error"]["source"], "ripht");
    assert_eq!(
        report["error"]["next"],
        serde_json::json!(["ripht", "runtime", "build", "--help"])
    );
    assert!(report["error"]["detail"].is_null());
}

#[test]
fn a_usage_error_explains_the_problem_and_shows_the_next_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .arg("--version")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "ripht 0.3.0-beta.1\n"
    );
}

/// `--provider-pin` replaces the reviewed provider pin, so only builds with the
/// `test-support` feature have it, and it is hidden from help there.
#[test]
#[cfg(not(feature = "test-support"))]
fn the_default_build_has_no_provider_pin_flag() {
    let output = Command::new(env!("CARGO_BIN_EXE_ripht"))
        .args(["runtime", "build", "--provider-pin", "pin.json"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unexpected argument '--provider-pin'")
    );
}
