#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;

use ripht::advanced::build::PhpRelease;
use ripht::execution::PHP_VERSION;

mod support;

use support::{json_report, ripht_command, tempdir};

#[test]
fn a_bad_project_file_names_the_file_and_keeps_parser_details_in_debug() {
    let temp = tempdir().unwrap();
    let file = temp.path().join("ripht.toml");
    fs::write(&file, "[php\nbuild = \"Maple Cable\"\n").unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["--config", file.to_str().unwrap(), "builds", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "builds", false);
    assert_eq!(report["error"]["code"], "config_toml_invalid");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(file.to_str().unwrap())
    );
    assert!(report["error"]["detail"].is_null());
}

#[test]
fn a_missing_build_names_its_store_and_leaves_record_details_in_debug() {
    let temp = tempdir().unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["use", "cedar-cable", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "use", false);
    assert_eq!(report["error"]["code"], "build_not_found");
    let store = temp.path().join(".ripht-test-home/builds");
    assert_eq!(
        report["error"]["message"],
        format!(
            "PHP build 'cedar-cable' is not installed in '{}'.",
            store.display()
        )
    );
    assert!(report["error"]["next"].is_null());
    assert!(report["error"]["detail"].is_null());
}

#[test]
fn an_unreadable_application_names_the_os_error() {
    let temp = tempdir().unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["ext", "check", "missing", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "ext.check", false);
    assert_eq!(report["error"]["code"], "application_unavailable");
    assert_eq!(report["error"]["source"], "os");
    assert!(report["error"]["detail"].is_string());
    assert_eq!(
        report["error"]["message"],
        "Ripht could not open 'missing'."
    );
}

#[test]
fn an_error_that_leaves_out_its_cause_says_how_to_see_it() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    fs::create_dir_all(home.join("builds/names.toml")).unwrap();
    let command = |arguments: &[&str], debug: &str| {
        let output = ripht_command(temp.path())
            .env("RIPHT_HOME", &home)
            .env("RIPHT_DEBUG", debug)
            .args(arguments)
            .output()
            .unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let hint = "Set RIPHT_DEBUG=1 and run the command again to see the cause.";

    let hidden = command(&["builds"], "0");
    assert!(hidden.contains(hint), "{hidden}");
    assert!(!hidden.contains("names.toml"), "{hidden}");
    let shown = command(&["builds"], "1");
    assert!(shown.contains("names.toml"), "{shown}");
    assert!(!shown.contains(hint), "{shown}");

    let explained = command(&["--config", "missing.toml", "builds"], "0");
    assert!(!explained.contains(hint), "{explained}");
    let usage = command(&["serve", "--bogus"], "0");
    assert!(!usage.contains(hint), "{usage}");
}

#[test]
fn invalid_settings_are_named_with_their_file_and_line() {
    let temp = tempdir().unwrap();
    let config = temp.path().join("config.toml");
    fs::write(&config, "[spc]\npath =\n").unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_HOME", temp.path())
        .args(["spc", "--version"])
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "error: Your Ripht settings contain invalid TOML. Check '{}'.\n  TOML parse error at line 2, column 7: string values must be quoted, expected literal string\n",
            config.display()
        )
    );
}

#[test]
fn a_damaged_build_record_is_named_with_the_way_out() {
    let temp = tempdir().unwrap();
    let builds = temp.path().canonicalize().unwrap().join("builds");
    fs::create_dir(&builds).unwrap();
    let refused = |arguments: &[&str]| {
        let output = ripht_command(temp.path())
            .env("RIPHT_HOME", temp.path())
            .args(arguments)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8(output.stderr).unwrap()
    };

    for (record, reason) in [
        (
            "'8.5.14' =\n",
            "TOML parse error at line 1, column 11: string values must be quoted, expected literal string",
        ),
        ("'8.5.14' = 3\n", "expected a build ID"),
    ] {
        fs::write(builds.join("names.toml"), record).unwrap();
        assert_eq!(
            refused(&["builds"]),
            format!(
                "error: The list of your PHP builds in '{}' is damaged: {reason}. Correct the file, or delete it and install your builds again with `ripht use` or `ripht add`.\n",
                builds.join("names.toml").display()
            )
        );
    }

    fs::remove_file(builds.join("names.toml")).unwrap();
    fs::write(builds.join("selection.toml"), "name = 3\n").unwrap();
    assert_eq!(
        refused(&["use"]),
        format!(
            "error: The record of your default PHP build in '{}' is damaged: expected a build name. Delete the file and choose your default again with `ripht use <version> --global`.\n",
            builds.join("selection.toml").display()
        )
    );
}

#[test]
fn a_store_that_cannot_be_read_is_named() {
    let temp = tempdir().unwrap();
    fs::write(temp.path().join("not-a-directory"), "").unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_HOME", temp.path().join("not-a-directory"))
        .args(["builds", "--json"])
        .output()
        .unwrap();

    let report = json_report(&output, "builds", false);
    assert_eq!(report["error"]["code"], "store_failed");
    let message = report["error"]["message"].as_str().unwrap();
    assert!(message.contains("not-a-directory/builds"), "{message}");
}

#[test]
fn a_refused_build_name_comes_with_the_whole_rule() {
    let temp = tempdir().unwrap();
    let output = ripht_command(temp.path())
        .args(["use", "builtin"])
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "error: 'builtin' is not a valid PHP build name. Use up to 64 letters, numbers, dots, dashes, or underscores, starting with a letter or number, and not `builtin`.\n"
    );
}

#[test]
fn a_command_reads_the_project_file_that_config_names() {
    let temp = tempdir().unwrap();
    fs::write(temp.path().join("cedar.toml"), "[php]\nbuild = 5\n").unwrap();
    fs::write(temp.path().join("craft.yml"), "php-version: 8.5.14\n").unwrap();
    for command in [
        &["serve"][..],
        &["doctor"],
        &["ext", "list"],
        &["ext", "check"],
        &["use"],
        &["builds"],
        &["add", "build"],
        &["remove", "cedar"],
        &["clean"],
        &["build", "craft.yml"],
    ] {
        let output = ripht_command(temp.path())
            .args(["--config", "cedar.toml"])
            .args(command)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{command:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("cedar.toml"), "{command:?}: {stderr}");
        assert!(
            stderr.contains("must be the name of a PHP build"),
            "{command:?}: {stderr}"
        );
    }
}

#[test]
fn serve_logs_json_to_a_pipe_unless_it_is_told_otherwise() {
    let temp = tempdir().unwrap();
    for (format, is_json) in [
        (&[][..], true),
        (&["--log-format", "json"], true),
        (&["--log-format", "compact"], false),
    ] {
        let output = ripht_command(temp.path())
            .args(["serve", "missing"])
            .args(format)
            .output()
            .unwrap();

        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("missing"), "{format:?}: {stderr}");
        for line in stderr.lines() {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(line).is_ok(),
                is_json,
                "{format:?}: {line}"
            );
        }
    }
}

#[test]
fn a_failed_start_is_reported_whatever_the_log_level() {
    let temp = tempdir().unwrap();
    for (arguments, rust_log) in [
        (&["--log-level", "off"][..], "info"),
        (&["--log-level", "ripht::access=info"], "info"),
        (&[], "off"),
    ] {
        let output = ripht_command(temp.path())
            .env("RUST_LOG", rust_log)
            .args(["serve", "missing"])
            .args(arguments)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "error: Ripht could not open 'missing'.\n  [os] No such file or directory (os error 2)\n",
            "{arguments:?}"
        );
    }

    let logged = ripht_command(temp.path())
        .env_remove("RUST_LOG")
        .args(["serve", "missing", "--log-format", "json"])
        .output()
        .unwrap();
    let event: serde_json::Value = serde_json::from_slice(&logged.stderr).unwrap();
    assert_eq!(event["event"], "server.error");
    assert_eq!(event["error_code"], "serve_failed");
    assert_eq!(event["reason_code"], "application_unavailable");
}

/// These errors come before the log starts, or keep it from starting.
#[test]
fn a_failed_start_is_logged_in_the_format_that_was_asked_for() {
    let temp = tempdir().unwrap();
    for (variable, arguments, reason) in [
        (("RIPHT_PHP_BUILD", "cedar"), &[][..], "build_not_found"),
        (("RIPHT_BUILD_STORE", "file"), &[], "php_home_unavailable"),
        (("RUST_LOG", "x=y=z"), &[], "logging_invalid"),
        (
            ("RUST_LOG", "info"),
            &["--log-level", "x=y=z"],
            "logging_invalid",
        ),
    ] {
        let start = |format: &str| {
            let output = ripht_command(temp.path())
                .env(variable.0, variable.1)
                .args(["serve", "--log-format", format])
                .args(arguments)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{variable:?}");
            assert!(output.stdout.is_empty(), "{variable:?}");
            String::from_utf8(output.stderr).unwrap()
        };

        let line = start("json");
        let event: serde_json::Value =
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_eq!(event["event"], "server.error", "{line}");
        assert_eq!(event["reason_code"], reason, "{line}");

        let text = start("compact");
        assert!(text.contains("ripht serve failed"), "{text}");
        assert!(text.contains(reason), "{text}");
        assert!(!text.contains("RIPHT_DEBUG"), "{text}");
    }
}

#[test]
fn a_settings_file_that_does_not_exist_is_named() {
    let temp = tempdir().unwrap();
    let missing = temp.path().canonicalize().unwrap().join("missing.toml");
    for command in [&["run", "-r", "1;"][..], &["builds"]] {
        let output = ripht_command(temp.path())
            .args(["--config", "missing.toml"])
            .args(command)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{command:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "error: The settings file '{}' does not exist.\n",
                missing.display()
            ),
            "{command:?}"
        );
    }
}

#[test]
fn run_takes_a_project_file_before_or_after_its_name() {
    let temp = tempdir().unwrap();
    let other = temp.path().canonicalize().unwrap().join("other.toml");
    let branch = PhpRelease::parse(PHP_VERSION).unwrap().branch();
    fs::write(&other, "[php]\nbuild = \"cedar\"\n").unwrap();
    fs::write(temp.path().join("plain.toml"), "").unwrap();
    let run = |arguments: &[&str]| {
        let output = ripht_command(temp.path())
            .args(arguments)
            .args(["-r", "echo 'ran';"])
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    for arguments in [
        &["--config", "other.toml", "run"][..],
        &["run", "--config", "other.toml"],
        &["run", "--config=other.toml"],
    ] {
        let (code, stdout, stderr) = run(arguments);

        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{arguments:?}");
        assert_eq!(
            stderr,
            format!(
                "error: PHP build 'cedar' from '{}' is not installed in '{}'.\n  \
                 next: ripht use {branch} --config {}\n",
                other.display(),
                temp.path().join(".ripht-test-home/builds").display(),
                other.display()
            ),
            "{arguments:?}"
        );
    }
    for arguments in [
        &["--config", "plain.toml", "run"][..],
        &["run", "--config", "plain.toml"],
    ] {
        assert_eq!(
            run(arguments),
            (Some(0), "ran".to_owned(), String::new()),
            "{arguments:?}"
        );
    }

    let output = ripht_command(temp.path())
        .args(["run", "--config"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Missing value for --config: expected a path to ripht.toml.\n"
    );
}
