use std::ffi::{OsStr, OsString};

use ripht_app::{DotenvFile, EnvVarInputError, EnvVarSource, EnvVarValue, EnvVars, Redactor};
use static_assertions::assert_impl_all;

assert_impl_all!(EnvVars: Send, Sync);

fn value<'env_vars>(env_vars: &'env_vars EnvVars, key: &str) -> &'env_vars OsStr {
    env_vars
        .get(key)
        .expect("effective entry")
        .value()
        .as_os_str()
}

#[test]
fn later_layers_win_and_name_their_source() {
    let builder = EnvVars::builder()
        .values("defaults", [("MODE", "base"), ("PORT", "8080")])
        .values("process", [("MODE", "prod")]);
    let env_vars = builder.build().expect("env vars");

    assert_eq!(value(&env_vars, "MODE"), OsStr::new("prod"));
    assert_eq!(env_vars.get("MODE").unwrap().source().name(), "process");
    assert_eq!(env_vars.get("PORT").unwrap().source().name(), "defaults");
    assert_eq!(env_vars.sources().len(), 2);
}

#[test]
fn composed_env_vars_keep_their_sources_and_values() {
    let first = EnvVars::builder()
        .values("defaults", [("MODE", "base"), ("PORT", "8080")])
        .build()
        .expect("env vars");
    let combined = EnvVars::builder()
        .env_vars(&first)
        .values("process", [("MODE", "prod")])
        .build()
        .expect("env vars");

    assert_eq!(combined.sources().len(), 2);
    assert_eq!(value(&combined, "MODE"), OsStr::new("prod"));
    assert_eq!(value(&combined, "PORT"), OsStr::new("8080"));
}

#[test]
fn dotenv_keeps_the_last_valid_assignment_of_each_name() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(
        &path,
        "# NOTE=skipped\r\nFLAG=true\r\n  FLAG = no\nFLAG=\"false\" \nBAD LINE\n1BAD=skipped\n\u{2003}MODE='it''s'\u{2003}\nQUOTE=\"\nEMPTY=\n",
    )
    .expect("dotenv");
    let env_vars = EnvVars::builder()
        .dotenv_file(DotenvFile::required(EnvVarSource::named("fixture"), &path))
        .build()
        .expect("env vars");
    let entries = env_vars
        .entries()
        .map(|entry| {
            (
                entry.key().as_os_str().to_str().unwrap(),
                entry.value().as_os_str().to_str().unwrap(),
                entry.line(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        entries,
        [
            ("EMPTY", "", Some(9)),
            ("FLAG", "false", Some(4)),
            ("MODE", "it''s", Some(7)),
            ("QUOTE", "\"", Some(8)),
        ]
    );
}

#[test]
fn optional_and_required_files_have_distinct_outcomes() {
    let directory = tempfile::tempdir().expect("directory");
    let missing = directory.path().join("missing.env");
    assert!(
        EnvVars::builder()
            .dotenv(&missing)
            .build()
            .unwrap()
            .sources()
            .is_empty()
    );

    let error = EnvVars::builder()
        .dotenv_required(&missing)
        .build()
        .expect_err("missing required file");
    assert!(matches!(
        error.input_error(),
        EnvVarInputError::RequiredFileMissing { path } if *path == missing
    ));
}

#[test]
fn build_reports_the_first_invalid_layer_without_its_values() {
    let error = EnvVars::builder()
        .values(
            "invalid",
            [
                (OsString::from("GOOD"), OsString::from("ok")),
                (OsString::from("BAD=NAME"), OsString::from("secret")),
            ],
        )
        .values("later", [("", "unused")])
        .build()
        .expect_err("invalid name");

    assert!(matches!(
        error.input_error(),
        EnvVarInputError::KeyContainsEquals { .. }
    ));
    assert!(!format!("{error:?}").contains("secret"));
    assert!(!error.to_string().contains("secret"));
    assert_eq!(error.site().name(), "invalid");

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let error = EnvVars::builder()
            .values(
                "invalid",
                [(
                    OsString::from("KEY"),
                    OsString::from_vec(b"bad\0value".to_vec()),
                )],
            )
            .build()
            .expect_err("NUL value");

        assert!(matches!(
            error.input_error(),
            EnvVarInputError::ValueContainsNul
        ));
    }
}

#[cfg(unix)]
#[test]
fn dotenv_values_preserve_non_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, b"OPAQUE=before-\xff-after\n").expect("dotenv");
    let env_vars = EnvVars::builder()
        .dotenv_required(&path)
        .build()
        .expect("env vars");

    assert_eq!(
        env_vars
            .var_os("OPAQUE")
            .expect("effective value")
            .as_bytes(),
        b"before-\xff-after"
    );
    assert_eq!(env_vars.var("OPAQUE"), Err(ripht_app::VarError::NotUnicode));
    assert_eq!(
        env_vars.var("MISSING"),
        Err(ripht_app::VarError::NotPresent)
    );
    let source = env_vars.get("OPAQUE").unwrap();
    assert_eq!(source.source().path(), Some(path.as_path()));
    assert_eq!(source.line(), Some(1));
}

#[test]
fn debug_output_never_contains_environment_values() {
    let secret = "debug-must-not-reveal-this";
    let builder = EnvVars::builder().values("fixture", [("API_KEY", secret)]);

    assert!(!format!("{builder:?}").contains(secret));
    let env_vars = builder.build().expect("env vars");
    assert!(!format!("{env_vars:?}").contains(secret));
    assert!(!format!("{:?}", env_vars.get("API_KEY")).contains(secret));
    assert!(!format!("{:?}", EnvVarValue::new(secret).expect("value")).contains(secret));
    assert!(!format!("{:?}", Redactor::new(secret)).contains(secret));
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

    let builder = EnvVars::builder()
        .values("first", [("Päth", "first")])
        .values("second", [("PÄTH", "second")]);
    let first_surrogate = OsString::from_wide(&[0xd800, b'a' as u16]);
    let later_surrogate = OsString::from_wide(&[0xd800, b'A' as u16]);
    let builder = builder.values(
        "surrogates",
        [
            (first_surrogate, OsString::from("first")),
            (later_surrogate.clone(), OsString::from("second")),
        ],
    );
    let env_vars = builder.build().expect("env vars");

    assert_eq!(env_vars.entries().len(), 2);
    assert_eq!(value(&env_vars, "pÄth"), OsStr::new("second"));
    assert_eq!(
        env_vars.get("PÄTH").expect("entry").key().as_os_str(),
        OsStr::new("PÄTH")
    );
    assert_eq!(
        env_vars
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
