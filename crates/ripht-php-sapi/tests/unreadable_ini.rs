//! The engine refuses to start with an INI entry PHP cannot read, and names it,
//! unless `SapiConfig::ignore_ini_errors` is set.
//!
//! PHP starts anyway after a syntax error, without the entries that follow, so
//! each case ends in `max_input_vars=77`, which PHP holds only when it read
//! them all. A failed startup is final for the process, so each case runs in
//! its own child.

use std::process::Command;

use ripht_php_sapi::{CliRequest, Engine, SapiConfig, SapiError};

const CHILD: &str = "RIPHT_UNREADABLE_INI_CASE";

struct Case {
    entries: &'static [(&'static str, &'static str)],
    /// `session.upload_progress.enabled` in php.ini.
    upload_progress: &'static str,
    outcome: Outcome,
}

enum Outcome {
    Starts {
        user_agent: &'static str,
        max_input_vars: &'static str,
    },
    RefusesDirective(&'static str),
    RefusesUploadProgress,
}

const fn refused(
    entries: &'static [(&'static str, &'static str)],
    directive: &'static str,
) -> Case {
    Case {
        entries,
        upload_progress: "1",
        outcome: Outcome::RefusesDirective(directive),
    }
}

/// The entry names the directive the check for unreadable entries looks for
/// after each one, so only the check for upload progress refuses it.
const fn refused_for_upload_progress(upload_progress: &'static str) -> Case {
    Case {
        entries: &[("user_agent", "''\tripht.next=it's")],
        upload_progress,
        outcome: Outcome::RefusesUploadProgress,
    }
}

const fn starts(
    entries: &'static [(&'static str, &'static str)],
    user_agent: &'static str,
) -> Case {
    Case {
        entries,
        upload_progress: "1",
        outcome: Outcome::Starts {
            user_agent,
            max_input_vars: "77",
        },
    }
}

const fn starts_without_the_rest(
    entries: &'static [(&'static str, &'static str)],
    user_agent: &'static str,
) -> Case {
    Case {
        entries,
        upload_progress: "1",
        outcome: Outcome::Starts {
            user_agent,
            max_input_vars: "1000",
        },
    }
}

const REFUSING: &[Case] = &[
    refused(&[("user_agent", "/logs/a~1")], "user_agent"),
    refused(&[("user_agent", "/logs/a(1)")], "user_agent"),
    refused(&[("user_agent", "a=b")], "user_agent"),
    refused(&[("user_agent", "a$")], "user_agent"),
    refused(&[("user_agent", "${")], "user_agent"),
    refused(&[("user_agent", "${HOME")], "user_agent"),
    refused(&[("user_agent", "'/logs/a")], "user_agent"),
    refused(&[("user_agent", "it's")], "user_agent"),
    refused(&[("user_agent", "\"/logs/a")], "user_agent"),
    // The second quote closes the first entry's, so PHP reports no error.
    refused(
        &[("user_agent", "\"a"), ("date.timezone", "UTC\"")],
        "user_agent",
    ),
    refused(
        &[("user_agent", "'a"), ("date.timezone", "'UTC'")],
        "user_agent",
    ),
    // The entries after a section heading belong to that section.
    refused(&[("user_agent", "''\t[PATH=/x]")], "user_agent"),
    refused(&[("user_agent", "''\t[HOST=x]")], "user_agent"),
    // After a quoted value, a tab can start a second entry.
    refused(&[("user_agent", "''\tnext=it's")], "user_agent"),
    refused(&[("user_agent", "''\tnext=1'")], "user_agent"),
    refused(&[("next", "it's")], "next"),
    // PHP knows the name that follows the bad entry from the one before it.
    refused(
        &[
            ("user_agent", "a"),
            ("date.timezone", "b~1"),
            ("user_agent", "c"),
        ],
        "date.timezone",
    ),
    refused_for_upload_progress("1"),
    refused_for_upload_progress("\"1\""),
    refused_for_upload_progress("On"),
    refused_for_upload_progress("\"On\""),
    refused_for_upload_progress("\"yes\""),
    refused_for_upload_progress("\"true\""),
    starts(&[("user_agent", "'/logs/a~1'")], "/logs/a~1"),
    starts(&[("user_agent", "\"/logs/a(1)\"")], "/logs/a(1)"),
    starts(&[("user_agent", "\"C:\\logs\\\"")], "C:\\logs\\"),
    starts(&[("user_agent", "")], ""),
    starts(&[("user_agent", "''")], ""),
    starts(&[("user_agent", "a"), ("user_agent", "b")], "b"),
    starts(&[("user_agent", "${precision}")], "7"),
    starts(
        &[("user_agent", "a"), ("user_agent", "${user_agent} \",b\"")],
        "a,b",
    ),
    starts(&[("error_reporting", "E_ALL & ~E_NOTICE")], "/default~1"),
    starts(&[("user_agent", "''\tnext=1")], ""),
    starts(&[("extension", "absent")], "/default~1"),
    starts(&[("zend_extension", "absent")], "/default~1"),
];

const IGNORING: &[Case] = &[
    starts_without_the_rest(&[("user_agent", "/logs/a~1")], "/logs/a"),
    starts_without_the_rest(&[("user_agent", "/logs/a(1)")], "/logs/a"),
    starts_without_the_rest(&[("user_agent", "it's")], "it"),
    starts_without_the_rest(&[("user_agent", "\"/logs/a")], "/default~1"),
    starts_without_the_rest(&[("user_agent", "${")], "/default~1"),
    starts_without_the_rest(
        &[("user_agent", "a"), ("date.timezone", "b~1")],
        "a",
    ),
    starts_without_the_rest(&[("user_agent", "''\t[PATH=/x]")], ""),
    starts(&[("user_agent", "'/logs/a~1'")], "/logs/a~1"),
];

#[test]
fn startup_refuses_the_entry_php_cannot_read() {
    run("startup_refuses_the_entry_php_cannot_read", REFUSING, false);
}

#[test]
fn ignoring_ini_errors_starts_php_without_the_lost_entries() {
    run(
        "ignoring_ini_errors_starts_php_without_the_lost_entries",
        IGNORING,
        true,
    );
}

/// The entries PHP lost can be the ones that restrict what the script may do.
#[test]
#[cfg_attr(windows, ignore = "opcache has no preloading on Windows")]
fn no_preload_script_runs_before_the_refusal() {
    let directory = tempfile::tempdir().expect("preload directory");
    let preload = directory
        .path()
        .join("preload.php");
    std::fs::write(&preload, "<?php touch(__DIR__ . '/preloaded');")
        .expect("write the preload script");
    let config = SapiConfig::new()
        .ini_entry("opcache.enable", "1")
        .ini_entry("opcache.preload", preload.to_string_lossy())
        // Opcache refuses to preload as root without it.
        .ini_entry("opcache.preload_user", "root")
        .ini_entry("user_agent", "/logs/a~1")
        .ini_entry("disable_functions", "touch");
    Engine::configure(config).expect("configure precedes the first start()");

    let started = Engine::start();

    assert!(
        matches!(&started, Err(SapiError::UnreadableIniDirective(name)) if name == "user_agent"),
        "{started:?}"
    );
    assert!(
        !directory
            .path()
            .join("preloaded")
            .exists(),
        "the preload script ran"
    );
}

/// Runs each case in its own child, as `test` alone.
fn run(test: &str, cases: &[Case], ignore_ini_errors: bool) {
    if let Some(case) = std::env::var_os(CHILD) {
        let case = case
            .to_str()
            .expect("a case number");
        return check(
            &cases[case
                .parse::<usize>()
                .expect("a case number")],
            ignore_ini_errors,
        );
    }

    for (index, case) in cases.iter().enumerate() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(CHILD, index.to_string())
            .output()
            .expect("the case runs");

        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(
            output.status.success(),
            "{:?} over {}\n{printed}",
            case.entries,
            case.upload_progress
        );
        // PHP reports it on stderr as it starts.
        assert!(
            printed
                .matches("syntax error")
                .count()
                <= 1,
            "{:?}\n{printed}",
            case.entries
        );
    }
}

#[cfg(unix)]
fn open_files() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("list the open files")
        .count()
}

/// Starts PHP with the case's entries over a php.ini and a default that set the
/// same directives, so PHP knows each name whether or not it reads the entry.
fn check(case: &Case, ignore_ini_errors: bool) {
    let directory = tempfile::tempdir().expect("INI directory");
    let ini = directory
        .path()
        .join("php.ini");
    std::fs::write(
        &ini,
        format!(
            "precision=7\ndate.timezone=UTC\nsession.upload_progress.enabled={}\n",
            case.upload_progress
        ),
    )
    .expect("write php.ini");
    let config = SapiConfig::new()
        .ignore_ini_errors(ignore_ini_errors)
        .ini_path(
            ini.to_str()
                .expect("UTF-8 INI path"),
        )
        // Defaults are taken as written, never read as php.ini text.
        .ini_default("user_agent", "/default~1");
    let config = case
        .entries
        .iter()
        .fold(config, |config, (name, value)| {
            config.ini_entry(*name, *value)
        })
        .ini_entry("max_input_vars", "77");
    Engine::configure(config).expect("configure precedes the first start()");
    #[cfg(unix)]
    let open_before = open_files();

    let started = Engine::start();

    #[cfg(unix)]
    if started.is_err() {
        assert_eq!(
            open_files(),
            open_before,
            "files a refused start leaves open"
        );
    }

    match case.outcome {
        Outcome::RefusesDirective(directive) => assert!(
            matches!(&started, Err(SapiError::UnreadableIniDirective(name)) if name == directive),
            "{started:?}"
        ),
        Outcome::RefusesUploadProgress => assert!(
            matches!(&started, Err(SapiError::InitializationFailed(reason)) if reason.starts_with("session.upload_progress.enabled is on")),
            "{started:?}"
        ),
        Outcome::Starts {
            user_agent,
            max_input_vars,
        } => {
            started.expect("PHP starts");
            let script = directory
                .path()
                .join("settings.php");
            std::fs::write(
                &script,
                "<?php echo ini_get('user_agent'), '|', ini_get('max_input_vars'), '|', (int) ini_get('session.upload_progress.enabled');",
            )
            .expect("write the script");
            let settings = Engine::execute(
                CliRequest::new()
                    .build(&script)
                    .expect("a request"),
            )
            .expect("the script runs")
            .text();
            assert_eq!(settings, format!("{user_agent}|{max_input_vars}|0"));
        }
    }
}
