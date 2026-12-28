//! The engine refuses to start with an INI entry PHP can't read, and names it.
//!
//! PHP starts anyway after a syntax error, without the entries that follow, so
//! each case ends in an entry a started engine must hold. A failed startup is
//! final for the process, so each case runs in its own child.

use std::process::Command;

use ripht_php_sapi::{CliRequest, Engine, SapiConfig, SapiError};

const CHILD: &str = "RIPHT_UNREADABLE_INI_CASE";

struct Case {
    entries: &'static [(&'static str, &'static str)],
    /// The directive startup refuses, or the `user_agent` PHP starts with.
    outcome: Result<&'static str, &'static str>,
}

const fn refused(
    entries: &'static [(&'static str, &'static str)],
    directive: &'static str,
) -> Case {
    Case {
        entries,
        outcome: Err(directive),
    }
}

const fn starts(
    entries: &'static [(&'static str, &'static str)],
    user_agent: &'static str,
) -> Case {
    Case {
        entries,
        outcome: Ok(user_agent),
    }
}

const CASES: &[Case] = &[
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
    // PHP knows the name that follows the bad entry from the one before it.
    refused(
        &[
            ("user_agent", "a"),
            ("date.timezone", "b~1"),
            ("user_agent", "c"),
        ],
        "date.timezone",
    ),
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
    starts(&[("extension", "absent")], "/default~1"),
    starts(&[("zend_extension", "absent")], "/default~1"),
];

#[test]
fn startup_refuses_the_entry_php_cannot_read() {
    if let Some(case) = std::env::var_os(CHILD) {
        let case = case
            .to_str()
            .expect("a case number");
        return check(
            &CASES[case
                .parse::<usize>()
                .expect("a case number")],
        );
    }

    for (index, case) in CASES.iter().enumerate() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "startup_refuses_the_entry_php_cannot_read"])
            .env(CHILD, index.to_string())
            .output()
            .expect("the case runs");

        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(output.status.success(), "{:?}\n{printed}", case.entries);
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

/// Starts PHP with the case's entries over a php.ini and a default that set the
/// same directives, so PHP knows each name whether or not it reads the entry.
fn check(case: &Case) {
    let directory = tempfile::tempdir().expect("INI directory");
    let ini = directory
        .path()
        .join("php.ini");
    std::fs::write(
        &ini,
        "precision=7\ndate.timezone=UTC\nsession.upload_progress.enabled=1\n",
    )
    .expect("write php.ini");
    let config = SapiConfig::new()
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

    let started = Engine::start();

    match case.outcome {
        Err(directive) => assert!(
            matches!(&started, Err(SapiError::UnreadableIniDirective(name)) if name == directive),
            "{started:?}"
        ),
        Ok(user_agent) => {
            started.expect("PHP reads every entry");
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
            assert_eq!(settings, format!("{user_agent}|77|0"));
        }
    }
}
