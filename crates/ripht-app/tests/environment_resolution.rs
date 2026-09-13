use std::ffi::{OsStr, OsString};
use std::process::Command;
use std::sync::Arc;

use ripht_app::{
    DotenvFile, DuplicateKeyPolicy, Environment, EnvironmentBuilder, EnvironmentInputError,
    EnvironmentIssueKind, EnvironmentIssueSeverity, EnvironmentPattern, EnvironmentSelection,
    EnvironmentSource, EnvironmentValue, Redactor,
};
use static_assertions::assert_impl_all;

assert_impl_all!(Environment: Send, Sync);

fn value<'environment>(environment: &'environment Environment, key: &str) -> &'environment OsStr {
    environment
        .get(OsStr::new(key))
        .expect("effective entry")
        .value()
        .as_os_str()
}

#[test]
fn later_layers_win_without_losing_provenance() {
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(
            EnvironmentSource::named("defaults"),
            [("MODE", "base"), ("PORT", "8080")],
        )
        .expect("defaults");
    builder
        .add_values(EnvironmentSource::named("process"), [("MODE", "prod")])
        .expect("process");
    let environment = builder.build();

    assert_eq!(value(&environment, "MODE"), OsStr::new("prod"));
    assert_eq!(environment.history(OsStr::new("MODE")).len(), 2);
    assert_eq!(
        environment.history(OsStr::new("MODE"))[0].source().name(),
        "defaults"
    );
    assert_eq!(
        environment.history(OsStr::new("MODE"))[1].source().name(),
        "process"
    );
    assert_eq!(environment.sources().len(), 2);
}

#[test]
fn composing_environments_preserves_sources_history_and_issues() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, b"MODE=base\nMODE=local\n").expect("dotenv");

    let mut first = EnvironmentBuilder::new();
    first.duplicate_keys(DuplicateKeyPolicy::Warning);
    first
        .add_dotenv(DotenvFile::required(
            EnvironmentSource::named(".env"),
            &path,
        ))
        .expect("base environment");
    let first = first.build();

    let mut combined = EnvironmentBuilder::new();
    combined.add_environment(&first);
    combined
        .add_values(EnvironmentSource::named("process"), [("MODE", "prod")])
        .expect("process");
    let combined = combined.build();

    assert_eq!(combined.sources().len(), 2);
    assert_eq!(combined.history(OsStr::new("MODE")).len(), 3);
    assert!(
        combined
            .issues()
            .iter()
            .any(|issue| issue.kind() == &EnvironmentIssueKind::DuplicateKey)
    );
}

#[test]
fn dotenv_diagnostics_are_typed_and_value_free() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(
        &path,
        b"\xef\xbb\xbfBAD=first\r\nFLAG=true\nFLAG=\"false\" \nBAD LINE\n",
    )
    .expect("dotenv");
    let mut builder = EnvironmentBuilder::new();
    builder.duplicate_keys(DuplicateKeyPolicy::Error);
    builder
        .add_dotenv(DotenvFile::required(
            EnvironmentSource::named("fixture"),
            &path,
        ))
        .expect("parsed diagnostics");
    let environment = builder.build();
    let kinds = environment
        .issues()
        .iter()
        .map(|issue| issue.kind())
        .collect::<Vec<_>>();

    assert!(kinds.contains(&&EnvironmentIssueKind::BomPrefix));
    assert!(kinds.contains(&&EnvironmentIssueKind::CrlfLineEnding));
    assert!(kinds.contains(&&EnvironmentIssueKind::MalformedKey));
    assert!(kinds.contains(&&EnvironmentIssueKind::StringBoolean));
    assert!(kinds.contains(&&EnvironmentIssueKind::DuplicateKey));
    assert!(kinds.contains(&&EnvironmentIssueKind::QuotedValue));
    assert!(kinds.contains(&&EnvironmentIssueKind::TrailingWhitespace));
    assert!(kinds.contains(&&EnvironmentIssueKind::MalformedLine));
    assert!(environment.issues().iter().any(|issue| {
        issue.severity() == EnvironmentIssueSeverity::Error
            && issue.kind().code() == "duplicate-key"
            && issue.line() == Some(3)
    }));
}

#[test]
fn unicode_whitespace_is_trimmed_from_utf8_dotenv_values() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, "\u{2003}MODE=value\u{2003}\n").expect("dotenv");
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_dotenv(DotenvFile::required(
            EnvironmentSource::named("fixture"),
            &path,
        ))
        .expect("Unicode whitespace");
    let environment = builder.build();

    assert_eq!(value(&environment, "MODE"), OsStr::new("value"));
    assert!(environment.issues().iter().any(|issue| {
        issue.kind() == &EnvironmentIssueKind::TrailingWhitespace && issue.line() == Some(1)
    }));
}

#[test]
fn optional_and_required_files_have_distinct_outcomes() {
    let directory = tempfile::tempdir().expect("directory");
    let missing = directory.path().join("missing.env");
    let mut builder = EnvironmentBuilder::new();

    builder
        .add_dotenv(DotenvFile::optional(
            EnvironmentSource::named("optional"),
            &missing,
        ))
        .expect("missing optional file");
    assert!(builder.build().sources().is_empty());

    let mut builder = EnvironmentBuilder::new();
    let error = builder
        .add_dotenv(DotenvFile::required(
            EnvironmentSource::named("required"),
            &missing,
        ))
        .expect_err("missing required file");

    assert!(matches!(
        error,
        EnvironmentInputError::RequiredFileMissing { path } if path == missing
    ));
}

#[test]
fn invalid_names_and_nul_values_are_rejected_transactionally() {
    let mut builder = EnvironmentBuilder::new();
    let error = builder
        .add_values(
            EnvironmentSource::named("invalid"),
            [
                (OsString::from("GOOD"), OsString::from("ok")),
                (OsString::from("BAD=NAME"), OsString::from("secret")),
            ],
        )
        .expect_err("invalid name");

    assert!(matches!(
        &error,
        EnvironmentInputError::KeyContainsEquals { .. }
    ));
    assert!(!format!("{error:?}").contains("secret"));
    assert!(!error.to_string().contains("secret"));
    assert!(builder.build().entries().next().is_none());

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let mut builder = EnvironmentBuilder::new();
        let error = builder
            .add_values(
                EnvironmentSource::named("invalid"),
                [(
                    OsString::from("KEY"),
                    OsString::from_vec(b"bad\0value".to_vec()),
                )],
            )
            .expect_err("NUL value");

        assert!(matches!(error, EnvironmentInputError::ValueContainsNul));
    }
}

#[cfg(unix)]
#[test]
fn dotenv_values_preserve_non_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, b"OPAQUE=before-\xff-after\n").expect("dotenv");
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_dotenv(DotenvFile::required(
            EnvironmentSource::named("fixture"),
            &path,
        ))
        .expect("non-UTF-8 value");
    let environment = builder.build();

    assert_eq!(
        value(&environment, "OPAQUE").as_bytes(),
        b"before-\xff-after"
    );

    let view = environment.select(&EnvironmentSelection::all());
    let mut command = Command::new("/usr/bin/env");
    view.replace_command(&mut command);
    let output = command.output().expect("child environment");

    assert!(output.status.success());
    assert!(
        output
            .stdout
            .split(|byte| *byte == b'\n')
            .any(|line| line == b"OPAQUE=before-\xff-after")
    );
}

#[test]
fn exact_and_prefix_selection_return_borrowed_values() {
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(
            EnvironmentSource::named("fixture"),
            [("PATH", "/bin"), ("LC_ALL", "C"), ("SECRET", "hidden")],
        )
        .expect("values");
    let environment = builder.build();
    let selection = EnvironmentSelection::none()
        .include(EnvironmentPattern::exact("PATH").expect("exact"))
        .include(EnvironmentPattern::prefix("LC_").expect("prefix"));
    let view = environment.select(&selection);
    let pairs = view.iter().collect::<Vec<_>>();

    assert_eq!(pairs.len(), 2);
    assert!(pairs.iter().any(|(key, _)| *key == OsStr::new("PATH")));
    assert!(pairs.iter().any(|(key, _)| *key == OsStr::new("LC_ALL")));
}

#[test]
fn selection_patterns_reject_invalid_inputs() {
    for prefix in [OsString::new(), OsString::from("BAD=PREFIX")] {
        assert!(matches!(
            EnvironmentPattern::prefix(prefix),
            Err(EnvironmentInputError::InvalidPattern { .. })
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        assert!(matches!(
            EnvironmentPattern::prefix(OsString::from_vec(b"BAD\0PREFIX".to_vec())),
            Err(EnvironmentInputError::InvalidPattern { .. })
        ));
    }
}

#[test]
fn command_projection_distinguishes_replacement_from_overlay() {
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(EnvironmentSource::named("fixture"), [("ONLY", "selected")])
        .expect("values");
    let environment = builder.build();
    let view = environment.select(&EnvironmentSelection::all());

    let mut replacement = Command::new("program");
    replacement.env("EXISTING", "value");
    view.replace_command(&mut replacement);
    let replacement = replacement.get_envs().collect::<Vec<_>>();

    assert_eq!(replacement.len(), 1);
    assert_eq!(
        replacement[0],
        (OsStr::new("ONLY"), Some(OsStr::new("selected")))
    );

    let mut overlay = Command::new("program");
    overlay.env("EXISTING", "value");
    view.overlay_command(&mut overlay);
    let overlay = overlay.get_envs().collect::<Vec<_>>();

    assert_eq!(overlay.len(), 2);
    assert!(overlay.contains(&(OsStr::new("EXISTING"), Some(OsStr::new("value")))));
    assert!(overlay.contains(&(OsStr::new("ONLY"), Some(OsStr::new("selected")))));
}

#[cfg(unix)]
#[test]
fn selected_values_reach_only_the_child_process() {
    let before = std::env::vars_os().collect::<Vec<_>>();
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(
            EnvironmentSource::named("fixture"),
            [("RIPHT_ENV_CHILD_PROOF", "visible")],
        )
        .expect("values");
    let environment = builder.build();
    let view = environment.select(&EnvironmentSelection::all());
    let mut command = Command::new("/usr/bin/env");
    view.replace_command(&mut command);
    let output = command.output().expect("child environment");

    assert!(output.status.success());
    assert!(
        output
            .stdout
            .split(|byte| *byte == b'\n')
            .any(|line| line == b"RIPHT_ENV_CHILD_PROOF=visible")
    );
    assert_eq!(std::env::vars_os().collect::<Vec<_>>(), before);
}

#[test]
fn debug_output_never_contains_environment_values() {
    let secret = "debug-must-not-reveal-this";
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(EnvironmentSource::named("fixture"), [("API_KEY", secret)])
        .expect("secret");

    assert!(!format!("{builder:?}").contains(secret));
    let environment = builder.build();
    assert!(!format!("{environment:?}").contains(secret));
    assert!(!format!("{:?}", environment.get(OsStr::new("API_KEY"))).contains(secret));
    assert!(!format!("{:?}", EnvironmentValue::new(secret).expect("value")).contains(secret));
    assert!(!format!("{:?}", environment.select(&EnvironmentSelection::all())).contains(secret));
    assert!(!format!("{:?}", Redactor::new(secret)).contains(secret));
}

#[test]
fn immutable_environment_supports_concurrent_selection() {
    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(EnvironmentSource::named("fixture"), [("MODE", "prod")])
        .expect("values");
    let environment = Arc::new(builder.build());
    let threads = (0..8)
        .map(|_| {
            let environment = Arc::clone(&environment);

            std::thread::spawn(move || {
                let view = environment.select(&EnvironmentSelection::all());
                assert_eq!(view.iter().count(), 1);
                assert_eq!(value(&environment, "MODE"), OsStr::new("prod"));
            })
        })
        .collect::<Vec<_>>();

    for thread in threads {
        thread.join().expect("selection thread");
    }
}

#[test]
fn generic_redaction_preserves_safe_text_and_line_endings() {
    let redactor = Redactor::default();
    let input = "safe=yes\r\nauth=opaque\nAuthorization: Bearer opaque\nhttps://user:pass@example.test/path";
    let output = redactor.redact(input);

    assert_eq!(redactor.replacement(), "<redacted>");
    assert_eq!(
        output,
        "safe=yes\r\nauth=<redacted>\nAuthorization: <redacted>\nhttps://<redacted>@example.test/path"
    );
    assert!(redactor.is_sensitive_key(OsStr::new("SESSION_KEY")));
    assert!(redactor.is_sensitive_key(OsStr::new("APIKEY")));
    assert!(!redactor.is_sensitive_key(OsStr::new("MONKEY")));
}

#[cfg(unix)]
#[test]
fn sensitive_key_detection_handles_non_utf8_names() {
    use std::os::unix::ffi::OsStringExt;

    let redactor = Redactor::default();

    assert!(redactor.is_sensitive_key(OsString::from_vec(b"PREFIX_\xff_TOKEN".to_vec())));
    assert!(!redactor.is_sensitive_key(OsString::from_vec(b"PREFIX_\xff_MONKEY".to_vec())));
}

#[test]
fn generic_redaction_preserves_empty_and_cr_only_lines() {
    let redactor = Redactor::default();
    let safe = "visible\r\n日本語\nlast\r";

    assert_eq!(redactor.redact(safe), safe);
    assert_eq!(redactor.redact(""), "");
    assert_eq!(redactor.redact("\r\n\n"), "\r\n\n");
    assert_eq!(
        redactor.redact("auth=opaque\r\nAuthorization: Bearer opaque\nsafe=yes\r\n"),
        "auth=<redacted>\r\nAuthorization: <redacted>\nsafe=yes\r\n"
    );
}

#[test]
fn generic_redaction_handles_nested_and_encoded_assignments_idempotently() {
    let redactor = Redactor::default();

    for (value, expected) in [
        (
            "tcp://localhost:6379?auth=opaque&database=2",
            "tcp://localhost:6379?auth=<redacted>&database=2",
        ),
        (
            "auth[]=account&auth[]=opaque&timeout=1",
            "auth[]=<redacted>&auth[]=<redacted>&timeout=1",
        ),
        (
            "auth[user]=account&auth[pass]=opaque&prefix=app",
            "auth[user]=<redacted>&auth[pass]=<redacted>&prefix=app",
        ),
        (
            "%61uth%5B%5D=account&aUtH%5bpass%5d=p%26ss&timeout=1",
            "%61uth%5B%5D=<redacted>&aUtH%5bpass%5d=<redacted>&timeout=1",
        ),
        (
            "auth[user.name]=account&auth[user name]=opaque&auth[日本語]=opaque&safe=yes",
            "auth[user.name]=<redacted>&auth[user name]=<redacted>&auth[日本語]=<redacted>&safe=yes",
        ),
        (
            "auth%5Buser.name%5D=account&auth%5Buser%20name%5D=opaque&auth%5B%E6%97%A5%E6%9C%AC%E8%AA%9E%5D=opaque&safe=yes",
            "auth%5Buser.name%5D=<redacted>&auth%5Buser%20name%5D=<redacted>&auth%5B%E6%97%A5%E6%9C%AC%E8%AA%9E%5D=<redacted>&safe=yes",
        ),
        (
            "prefix=日本語&auth=密碼&database=2",
            "prefix=日本語&auth=<redacted>&database=2",
        ),
        (
            "authenticator=visible&tokenizer=visible&client_secretary=visible",
            "authenticator=visible&tokenizer=visible&client_secretary=visible",
        ),
        (
            "auth[bad=value&auth[]=opaque&safe=yes",
            "auth[bad=value&auth[]=<redacted>&safe=yes",
        ),
    ] {
        let redacted = redactor.redact(value);

        assert_eq!(redacted, expected, "input: {value}");
        assert_eq!(redactor.redact(&redacted), expected, "second pass: {value}");
    }
}

#[cfg(windows)]
#[test]
fn windows_names_compare_case_insensitively_and_preserve_later_spelling() {
    use std::os::windows::ffi::OsStringExt;

    let mut builder = EnvironmentBuilder::new();
    builder
        .add_values(EnvironmentSource::named("first"), [("Päth", "first")])
        .expect("first");
    builder
        .add_values(EnvironmentSource::named("second"), [("PÄTH", "second")])
        .expect("second");
    let first_surrogate = OsString::from_wide(&[0xd800, b'a' as u16]);
    let later_surrogate = OsString::from_wide(&[0xd800, b'A' as u16]);
    builder
        .add_values(
            EnvironmentSource::named("surrogates"),
            [
                (first_surrogate, OsString::from("first")),
                (later_surrogate.clone(), OsString::from("second")),
            ],
        )
        .expect("unpaired surrogate names");
    let environment = builder.build();
    let selection =
        EnvironmentSelection::none().include(EnvironmentPattern::prefix("pä").expect("prefix"));

    assert_eq!(environment.entries().len(), 2);
    assert_eq!(value(&environment, "pÄth"), OsStr::new("second"));
    assert_eq!(
        environment
            .get(OsStr::new("PÄTH"))
            .expect("entry")
            .key()
            .as_os_str(),
        OsStr::new("PÄTH")
    );
    assert_eq!(environment.select(&selection).iter().count(), 1);
    let (history_key, history) = environment
        .histories()
        .find(|(key, _)| key.as_os_str() == OsStr::new("PÄTH"))
        .expect("case-insensitive history");
    assert_eq!(history_key.as_os_str(), OsStr::new("PÄTH"));
    assert_eq!(history.len(), 2);
    assert_eq!(
        environment
            .get(&later_surrogate)
            .expect("surrogate entry")
            .value()
            .as_os_str(),
        OsStr::new("second")
    );
}

#[cfg(windows)]
#[test]
fn sensitive_key_detection_handles_unpaired_surrogates() {
    use std::os::windows::ffi::OsStringExt;

    let redactor = Redactor::default();
    let sensitive = OsString::from_wide(&[
        b'P' as u16,
        b'R' as u16,
        b'E' as u16,
        b'F' as u16,
        b'I' as u16,
        b'X' as u16,
        b'_' as u16,
        0xd800,
        b'_' as u16,
        b'T' as u16,
        b'O' as u16,
        b'K' as u16,
        b'E' as u16,
        b'N' as u16,
    ]);

    assert!(redactor.is_sensitive_key(sensitive));
}
