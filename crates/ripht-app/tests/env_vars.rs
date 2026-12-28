use std::ffi::{OsStr, OsString};
use std::process::Command;
use std::sync::Arc;

use ripht_app::{
    DotenvFile, DuplicateKeyPolicy, EnvVarInputError, EnvVarIssueKind, EnvVarIssueSeverity,
    EnvVarPattern, EnvVarSelection, EnvVarSource, EnvVarValue, EnvVars, Redactor,
};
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
fn later_layers_win_without_losing_provenance() {
    let builder = EnvVars::builder()
        .values("defaults", [("MODE", "base"), ("PORT", "8080")])
        .values("process", [("MODE", "prod")]);
    let env_vars = builder.build().expect("env vars");

    assert_eq!(value(&env_vars, "MODE"), OsStr::new("prod"));
    assert_eq!(env_vars.history("MODE").len(), 2);
    assert_eq!(env_vars.history("MODE")[0].source().name(), "defaults");
    assert_eq!(env_vars.history("MODE")[1].source().name(), "process");
    assert_eq!(env_vars.sources().len(), 2);
}

#[test]
fn composing_env_vars_preserves_sources_history_and_issues() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, b"MODE=base\nMODE=local\n").expect("dotenv");

    let first = EnvVars::builder()
        .duplicate_keys(DuplicateKeyPolicy::Warning)
        .dotenv_file(DotenvFile::required(EnvVarSource::named(".env"), &path));
    let first = first.build().expect("env vars");

    let combined = EnvVars::builder()
        .env_vars(&first)
        .values("process", [("MODE", "prod")]);
    let combined = combined.build().expect("env vars");

    assert_eq!(combined.sources().len(), 2);
    assert_eq!(combined.history("MODE").len(), 3);
    assert!(
        combined
            .issues()
            .iter()
            .any(|issue| issue.kind() == &EnvVarIssueKind::DuplicateKey)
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
    let builder = EnvVars::builder()
        .duplicate_keys(DuplicateKeyPolicy::Error)
        .dotenv_file(DotenvFile::required(EnvVarSource::named("fixture"), &path));
    let env_vars = builder.build().expect("env vars");
    let kinds = env_vars
        .issues()
        .iter()
        .map(|issue| issue.kind())
        .collect::<Vec<_>>();

    assert!(kinds.contains(&&EnvVarIssueKind::BomPrefix));
    assert!(kinds.contains(&&EnvVarIssueKind::CrlfLineEnding));
    assert!(kinds.contains(&&EnvVarIssueKind::MalformedKey));
    assert!(kinds.contains(&&EnvVarIssueKind::StringBoolean));
    assert!(kinds.contains(&&EnvVarIssueKind::DuplicateKey));
    assert!(kinds.contains(&&EnvVarIssueKind::QuotedValue));
    assert!(kinds.contains(&&EnvVarIssueKind::TrailingWhitespace));
    assert!(kinds.contains(&&EnvVarIssueKind::MalformedLine));
    assert!(env_vars.issues().iter().any(|issue| {
        issue.severity() == EnvVarIssueSeverity::Error
            && issue.kind().code() == "duplicate-key"
            && issue.line() == Some(3)
    }));
}

#[test]
fn unicode_whitespace_is_trimmed_from_utf8_dotenv_values() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join(".env");
    std::fs::write(&path, "\u{2003}MODE=value\u{2003}\n").expect("dotenv");
    let builder =
        EnvVars::builder().dotenv_file(DotenvFile::required(EnvVarSource::named("fixture"), &path));
    let env_vars = builder.build().expect("env vars");

    assert_eq!(value(&env_vars, "MODE"), OsStr::new("value"));
    assert!(env_vars.issues().iter().any(|issue| {
        issue.kind() == &EnvVarIssueKind::TrailingWhitespace && issue.line() == Some(1)
    }));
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

    let view = env_vars.select(&EnvVarSelection::all());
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
    let builder = EnvVars::builder().values(
        "fixture",
        [("PATH", "/bin"), ("LC_ALL", "C"), ("SECRET", "hidden")],
    );
    let env_vars = builder.build().expect("env vars");
    let selection = EnvVarSelection::none()
        .include(EnvVarPattern::exact("PATH").expect("exact"))
        .include(EnvVarPattern::prefix("LC_").expect("prefix"));
    let view = env_vars.select(&selection);
    let pairs = view.iter().collect::<Vec<_>>();

    assert_eq!(pairs.len(), 2);
    assert!(pairs.iter().any(|(key, _)| *key == OsStr::new("PATH")));
    assert!(pairs.iter().any(|(key, _)| *key == OsStr::new("LC_ALL")));
}

#[test]
fn selection_patterns_reject_invalid_inputs() {
    for prefix in [OsString::new(), OsString::from("BAD=PREFIX")] {
        assert!(matches!(
            EnvVarPattern::prefix(prefix),
            Err(EnvVarInputError::InvalidPattern { .. })
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        assert!(matches!(
            EnvVarPattern::prefix(OsString::from_vec(b"BAD\0PREFIX".to_vec())),
            Err(EnvVarInputError::InvalidPattern { .. })
        ));
    }
}

#[test]
fn command_projection_distinguishes_replacement_from_overlay() {
    let builder = EnvVars::builder().values("fixture", [("ONLY", "selected")]);
    let env_vars = builder.build().expect("env vars");
    let view = env_vars.select(&EnvVarSelection::all());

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
    let builder = EnvVars::builder().values("fixture", [("RIPHT_ENV_CHILD_PROOF", "visible")]);
    let env_vars = builder.build().expect("env vars");
    let view = env_vars.select(&EnvVarSelection::all());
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
    let builder = EnvVars::builder().values("fixture", [("API_KEY", secret)]);

    assert!(!format!("{builder:?}").contains(secret));
    let env_vars = builder.build().expect("env vars");
    assert!(!format!("{env_vars:?}").contains(secret));
    assert!(!format!("{:?}", env_vars.get("API_KEY")).contains(secret));
    assert!(!format!("{:?}", EnvVarValue::new(secret).expect("value")).contains(secret));
    assert!(!format!("{:?}", env_vars.select(&EnvVarSelection::all())).contains(secret));
    assert!(!format!("{:?}", Redactor::new(secret)).contains(secret));
}

#[test]
fn immutable_env_vars_support_concurrent_selection() {
    let builder = EnvVars::builder().values("fixture", [("MODE", "prod")]);
    let env_vars = Arc::new(builder.build().expect("env vars"));
    let threads = (0..8)
        .map(|_| {
            let env_vars = Arc::clone(&env_vars);

            std::thread::spawn(move || {
                let view = env_vars.select(&EnvVarSelection::all());
                assert_eq!(view.iter().count(), 1);
                assert_eq!(value(&env_vars, "MODE"), OsStr::new("prod"));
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

#[test]
fn sensitive_key_detection_reads_camel_case_and_joined_names() {
    let redactor = Redactor::default();
    let sensitive = [
        "PGPASSWORD",
        "accessToken",
        "apiKey",
        "clientSecret",
        "passwd",
        "DB_PASSWD",
        "passphrase",
        "SSH_PASSPHRASE",
        "JWTSecret",
        "CSRFToken",
        "APIToken",
        "SSHKey",
        "AWSSecret",
        "PASSWORD1",
        "APP_KEY2",
        "tokens",
        "passwords",
        "secrets",
        "tOKEN",
        "AuTh",
    ];
    let ordinary = [
        "MONKEY",
        "keyboard",
        "tokenizer",
        "author",
        "authorName",
        "compass",
        "bypass",
        "keys",
    ];

    assert_eq!(
        sensitive.map(|name| (name, redactor.is_sensitive_key(name))),
        sensitive.map(|name| (name, true))
    );
    assert_eq!(
        ordinary.map(|name| (name, redactor.is_sensitive_key(name))),
        ordinary.map(|name| (name, false))
    );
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
            "auth[bad=<redacted>&auth[]=<redacted>&safe=yes",
        ),
    ] {
        let redacted = redactor.redact(value);

        assert_eq!(redacted, expected, "input: {value}");
        assert_eq!(redactor.redact(&redacted), expected, "second pass: {value}");
    }
}

#[test]
fn redaction_hides_the_value_of_every_sensitive_name() {
    let redactor = Redactor::default();

    for (value, expected) in [
        ("REDIS_PASSWORD=x", "REDIS_PASSWORD=<redacted>"),
        ("APP_KEY=base64:c2VjcmV0", "APP_KEY=<redacted>"),
        (
            "AWS_SECRET_ACCESS_KEY=abc/def+1 AWS_REGION=us-east-1",
            "AWS_SECRET_ACCESS_KEY=<redacted> AWS_REGION=us-east-1",
        ),
        (
            "GET /reset?token=x&a=b HTTP/1.1",
            "GET /reset?token=<redacted>&a=b HTTP/1.1",
        ),
        (
            "user[name]=ana&user[password]=x&a=b",
            "user[name]=ana&user[password]=<redacted>&a=b",
        ),
        (
            "CACHE_URL=redis://user:pass@cache:6379/0",
            "CACHE_URL=redis://<redacted>@cache:6379/0",
        ),
        ("password='two words' a=b", "password='<redacted>' a=b"),
        ("password='日本 語' a=b", "password='<redacted>' a=b"),
        ("password=\"no closing quote", "password=\"<redacted>"),
        (
            "SET password = 'it''s here', name = 'ana'",
            "SET password = '<redacted>', name = 'ana'",
        ),
        (
            "['password' => 'two words', 'a' => 'b']",
            "['password' => '<redacted>', 'a' => 'b']",
        ),
        (
            "[password] => x [a] => b",
            "[password] => <redacted> [a] => b",
        ),
    ] {
        let redacted = redactor.redact(value);

        assert_eq!(redacted, expected, "input: {value}");
        assert_eq!(redactor.redact(&redacted), expected, "second pass: {value}");
    }
}

#[test]
fn redaction_hides_sensitive_json_members() {
    let redactor = Redactor::default();

    for (value, expected) in [
        (
            r#"{"password":"x","a":1}"#,
            r#"{"password":"<redacted>","a":1}"#,
        ),
        (
            r#"{ "password" : "two words, and more", "a" : 1 }"#,
            r#"{ "password" : "<redacted>", "a" : 1 }"#,
        ),
        (
            r#"{"password":"a\"b, c\\","a":1}"#,
            r#"{"password":"<redacted>","a":1}"#,
        ),
        (
            r#"[{"id":1},{"db":{"host":"h","password":"x"},"a":1}]"#,
            r#"[{"id":1},{"db":{"host":"h","password":"<redacted>"},"a":1}]"#,
        ),
        (
            r#"{"a":1,"credentials":{"user":"ana","code":"x y"}}"#,
            r#"{"a":1,"credentials":<redacted>"#,
        ),
        (
            r#"{"authorization":"Bearer abc","a":1}"#,
            r#"{"authorization":"<redacted>","a":1}"#,
        ),
        (
            r#"{"body":"{\"password\":\"a\\\"b, c\\\\\",\"a\":1}"}"#,
            r#"{"body":"{\"password\":\"<redacted>\",\"a\":1}"}"#,
        ),
        (
            r#"{"body":"password=\"cut short","a":1}"#,
            r#"{"body":"password=\"<redacted>","a":1}"#,
        ),
    ] {
        let redacted = redactor.redact(value);

        assert_eq!(redacted, expected, "input: {value}");
        assert_eq!(redactor.redact(&redacted), expected, "second pass: {value}");
    }
}

#[test]
fn redaction_hides_authorization_and_cookies_to_the_end_of_the_line() {
    let redactor = Redactor::default();

    for (value, expected) in [
        (
            "Authorization: Bearer abc\nHost: example.test",
            "Authorization: <redacted>\nHost: example.test",
        ),
        ("authorization=Bearer abc", "authorization=<redacted>"),
        (
            "Proxy-Authorization: Digest username=\"ana\", response=\"x\"",
            "Proxy-Authorization: <redacted>",
        ),
        (
            "[HTTP_AUTHORIZATION] => Basic abc",
            "[HTTP_AUTHORIZATION] => <redacted>",
        ),
        ("X-Api-Key: abc,def", "X-Api-Key: <redacted>"),
        ("Cookie: sid=abc; theme=dark", "Cookie: <redacted>"),
        (
            "Set-Cookie: sid=abc; Path=/; HttpOnly",
            "Set-Cookie: <redacted>",
        ),
        ("HTTP_COOKIE=sid=abc; theme=dark", "HTTP_COOKIE=<redacted>"),
    ] {
        assert_eq!(redactor.redact(value), expected, "input: {value}");
    }
}

#[test]
fn redaction_leaves_ordinary_text_unchanged() {
    let redactor = Redactor::default();

    for value in [
        "KEYBOARD=us",
        "monkey=1",
        "tokenizer=on",
        "Your password was changed.",
        "Enter the password:",
        r#"Undefined array key "password" in login.php:12"#,
        "Auth::user() and Token::create() returned null",
        r#"{"author":"ana","keys":[1,2]}"#,
        "https://example.test/a@b?page=2",
    ] {
        assert_eq!(redactor.redact(value), value);
    }
}

#[test]
fn redaction_stays_fast_on_a_long_line() {
    let redactor = Redactor::default();

    // Reading any of these lines more than once per character takes minutes.
    for piece in ["a[", "\\", "[", "key ", "key\\", "key[", "://", "key=\"\\"] {
        redactor.redact(&piece.repeat(200_000));
    }

    let line = "token=x&page=2&".repeat(100_000);

    assert_eq!(
        redactor.redact(&line),
        "token=<redacted>&page=2&".repeat(100_000)
    );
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
    let selection = EnvVarSelection::none().include(EnvVarPattern::prefix("pä").expect("prefix"));

    assert_eq!(env_vars.entries().len(), 2);
    assert_eq!(value(&env_vars, "pÄth"), OsStr::new("second"));
    assert_eq!(
        env_vars.get("PÄTH").expect("entry").key().as_os_str(),
        OsStr::new("PÄTH")
    );
    assert_eq!(env_vars.select(&selection).iter().count(), 1);
    let (history_key, history) = env_vars
        .histories()
        .find(|(key, _)| key.as_os_str() == OsStr::new("PÄTH"))
        .expect("case-insensitive history");
    assert_eq!(history_key.as_os_str(), OsStr::new("PÄTH"));
    assert_eq!(history.len(), 2);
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
