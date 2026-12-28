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
    assert_eq!(env_vars.var("OPAQUE"), Err(ripht_app::VarError::NotUtf8));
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
fn sensitive_keys_contain_a_secret_word() {
    let redactor = Redactor::default();
    let sensitive = [
        "SESSION_KEY",
        "APIKEY",
        "token",
        "tokens",
        "secret",
        "secrets",
        "password",
        "passwords",
        "PGPASSWORD",
        "DB_PASS",
        "DB_PASSWD",
        "SSH_PASSPHRASE",
        "DB_PWD",
        "mysqli.default_pw",
        "SENTRY_DSN",
        "credential",
        "credentials",
        "private",
        "X-Signature",
        "auth",
        "authorization",
        "cookie",
        "cookies",
        "accessToken",
        "apiKey",
        "clientSecret",
        "JWTSecret",
        "SSHKey",
        "PASSWORD1",
        "APP_KEY2",
        "tOKEN",
        "AuTh",
    ];
    let ordinary = [
        "MONKEY",
        "keyboard",
        "keys",
        "tokenizer",
        "secretary",
        "author",
        "authorName",
        "authenticator",
        "compass",
        "bypass",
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
fn redaction_hides_secrets_and_keeps_the_rest_of_the_line() {
    let redactor = Redactor::default();
    let lines = [
        // URL credentials
        (
            "https://user:hunter2@example.test/path",
            "https://<redacted>@example.test/path",
        ),
        (
            "CACHE_URL=redis://user:hunter2@cache:6379/0",
            "CACHE_URL=redis://<redacted>@cache:6379/0",
        ),
        ("mysql://root:hunt@er2@db/app", "mysql://<redacted>@db/app"),
        (
            r#"{"app_url":"http://localhost","database_url":"mysql://root:hunter2@db/app"}"#,
            r#"{"app_url":"http://localhost","database_url":"mysql://<redacted>@db/app"}"#,
        ),
        (
            "hosts=https://u:p@es1.test:9200,https://u:hunter2@es2.test:9200",
            "hosts=https://<redacted>@es1.test:9200,https://<redacted>@es2.test:9200",
        ),
        (
            r#"{"database_url":"mysql:\/\/root:hunter2@db\/app"}"#,
            r#"{"database_url":"mysql:\/\/<redacted>@db\/app"}"#,
        ),
        (
            r#"{"body":"{\"database_url\":\"mysql:\\\/\\\/root:hunter2@db\"}"}"#,
            r#"{"body":"{\"database_url\":\"mysql:\\\/\\\/<redacted>@db\"}"}"#,
        ),
        // Unquoted values
        ("REDIS_PASSWORD=hunter2", "REDIS_PASSWORD=<redacted>"),
        ("APP_KEY=base64:aHVudGVyMg==", "APP_KEY=<redacted>"),
        (
            "AWS_SECRET_ACCESS_KEY=hunter/2+1 AWS_REGION=us-east-1",
            "AWS_SECRET_ACCESS_KEY=<redacted> AWS_REGION=us-east-1",
        ),
        (
            "token=hunter2,page=2;token=hunter2;page=3",
            "token=<redacted>,page=2;token=<redacted>;page=3",
        ),
        (
            "prefix=日本語&auth=密碼&database=2",
            "prefix=日本語&auth=<redacted>&database=2",
        ),
        ("token_año=hunter2", "token_año=<redacted>"),
        (r"C:\app\token=hunter2 a=b", r"C:\app\token=<redacted> a=b"),
        // Values that are assignments themselves
        (
            "DB_PASSWORD= Authorization: Bearer hunter2",
            "DB_PASSWORD= <redacted>",
        ),
        (
            "password= auth=\"Bearer hunter2\" a=b",
            "password= <redacted> a=b",
        ),
        ("$password = $token = 'hunter2';", "$password = <redacted>;"),
        ("password: MyPass=hunter2 a=b", "password: <redacted> a=b"),
        (
            "cache key: token:42 expired",
            "cache key: <redacted> expired",
        ),
        // Query strings
        (
            "GET /reset?token=hunter2&a=b HTTP/1.1",
            "GET /reset?token=<redacted>&a=b HTTP/1.1",
        ),
        (
            r#"{"url":"/reset?a=b\u0026token=hunter2"}"#,
            r#"{"url":"/reset?a=b\u0026token=<redacted>"#,
        ),
        (
            "user[name]=ana&user[password]=hunter2&auth[]=hunter2&a=b",
            "user[name]=ana&user[password]=<redacted>&auth[]=<redacted>&a=b",
        ),
        (
            "auth[user.name]=hunter2&auth[user name]=hunter2&auth[日本語]=hunter2&a=b",
            "auth[user.name]=<redacted>&auth[user name]=<redacted>&auth[日本語]=<redacted>&a=b",
        ),
        (
            "%61uth%5B%5D=hunter2&aUtH%5buser.name%5d=p%26ss&%5Bauth%5D=hunter2&a=b",
            "%61uth%5B%5D=<redacted>&aUtH%5buser.name%5d=<redacted>&%5Bauth%5D=<redacted>&a=b",
        ),
        (
            "auth[bad=hunter2&auth[]=hunter2&a=b",
            "auth[bad=<redacted>&auth[]=<redacted>&a=b",
        ),
        ("data[token: hunter2 a", "data[token: <redacted> a"),
        ("token[a[b].c]=hunter2 a", "token[a[b].c]=<redacted> a"),
        // Quoted values
        ("password='hunter2 二' a=b", "password='<redacted>' a=b"),
        ("password=\"hunter2 and more", "password=\"<redacted>"),
        (
            "SET password = 'it''s hunter2', name = 'ana'",
            "SET password = '<redacted>', name = 'ana'",
        ),
        (
            "update `users` set `password` = 'hunter2' where `id` = 1",
            "update `users` set `password` = '<redacted>' where `id` = 1",
        ),
        // PHP source and dumps
        (
            "['password' => 'hunter2 x', 'a' => 'b']",
            "['password' => '<redacted>', 'a' => 'b']",
        ),
        (
            "if ($password === 'hunter2') {",
            "if ($password === '<redacted>') {",
        ),
        (
            "if ($password == 'hunter2') {",
            "if ($password == '<redacted>') {",
        ),
        (
            "if ($password !== 'hunter2') {",
            "if ($password !== '<redacted>') {",
        ),
        (
            "$password ??= 'hunter2'; $token .= 'hunter2';",
            "$password ??= '<redacted>'; $token .= '<redacted>';",
        ),
        ("password := 'hunter2'", "password := '<redacted>'"),
        (
            "[password] => hunter2 [a] => b",
            "[password] => <redacted> [a] => b",
        ),
        (
            "[password:protected] => hunter2 [a] => b",
            "[password:protected] => <redacted> [a] => b",
        ),
        (
            r"[api_token:App\User:private] => hunter2 [a] => b",
            r"[api_token:App\User:private] => <redacted> [a] => b",
        ),
        ("token:protected]hunter2", "token:<redacted>"),
        (
            "password: hunter2 a:private] => b",
            "password: <redacted> a:private] => <redacted>",
        ),
        ("'auth' => array('ana', 'hunter2')", "'auth' => <redacted>"),
        (
            "[auth] => Array ( [0] => ana [1] => hunter2 )",
            "[auth] => <redacted>",
        ),
        ("auth=('ana', 'hunter2')", "auth=<redacted>"),
        (
            "[token] => stdClass Object ( [value] => hunter2 )",
            "[token] => <redacted>",
        ),
        // JSON
        (
            r#"[{"db":{"host":"h","password":"hunter2"},"a":1}]"#,
            r#"[{"db":{"host":"h","password":"<redacted>"},"a":1}]"#,
        ),
        (
            r#"{ "password" : "hunter2, and more", "a" : 1 }"#,
            r#"{ "password" : "<redacted>", "a" : 1 }"#,
        ),
        (
            r#"{"password":"a\", hunter2\\","a":1}"#,
            r#"{"password":"<redacted>","a":1}"#,
        ),
        (
            r#"{"authorization":"Bearer hunter2","a":1}"#,
            r#"{"authorization":"<redacted>","a":1}"#,
        ),
        (
            r#"{"a":1,"credentials":{"user":"ana","code":"hunter2"}}"#,
            r#"{"a":1,"credentials":<redacted>"#,
        ),
        (
            r#"{"a":1,"tokens":["one", "hunter2"]}"#,
            r#"{"a":1,"tokens":<redacted>"#,
        ),
        (
            r#"{"body":"{\"password\":\"a\\\", hunter2\\\\\",\"a\":1}"}"#,
            r#"{"body":"{\"password\":\"<redacted>\",\"a\":1}"}"#,
        ),
        (
            r#"{"body":"password=\"hunter2","a":1}"#,
            r#"{"body":"password=\"<redacted>","a":1}"#,
        ),
        (
            r#"{"body":"a=b\ntoken=hunter2"}"#,
            r#"{"body":"a=b\ntoken=<redacted>"#,
        ),
        (
            r#"{"body":"a\ttoken=hunter2 \rtoken=hunter2 "}"#,
            r#"{"body":"a\ttoken=<redacted> \rtoken=<redacted> "}"#,
        ),
        // Headers
        ("Authorization: Bearer hunter2", "Authorization: <redacted>"),
        ("authorization=Bearer hunter2", "authorization=<redacted>"),
        (
            "Proxy-Authorization: Digest username=\"ana\", response=\"hunter2\"",
            "Proxy-Authorization: <redacted>",
        ),
        ("X-Api-Key: abc,hunter2", "X-Api-Key: <redacted>"),
        ("X-Auth-Token: Bearer hunter2", "X-Auth-Token: <redacted>"),
        ("auth: basic hunter2", "auth: <redacted>"),
        ("Cookie: theme=dark; sid=hunter2", "Cookie: <redacted>"),
        ("Cookie: auth=ana; sid=hunter2", "Cookie: <redacted>"),
        (
            "Set-Cookie: sid=hunter2; Path=/; HttpOnly",
            "Set-Cookie: <redacted>",
        ),
        (
            "HTTP_COOKIE=theme=dark; sid=hunter2",
            "HTTP_COOKIE=<redacted>",
        ),
        (
            "$_SERVER['HTTP_AUTHORIZATION'] => Bearer hunter2",
            "$_SERVER['HTTP_AUTHORIZATION'] => <redacted>",
        ),
        (
            "$_SERVER['HTTP_COOKIE'] => theme=dark; sid=hunter2",
            "$_SERVER['HTTP_COOKIE'] => <redacted>",
        ),
        (
            "$_SERVER['HTTP_X_API_KEY'] => abc,hunter2",
            "$_SERVER['HTTP_X_API_KEY'] => <redacted>",
        ),
        (
            "headers[Authorization][0]=Bearer hunter2",
            "headers[Authorization][0]=<redacted>",
        ),
        (
            "authorizationHeader: Bearer hunter2",
            "authorizationHeader: <redacted>",
        ),
        (
            r#"{"request":"POST / HTTP/1.1\r\nhost: x\r\nauthorization: Bearer hunter2\r\n"}"#,
            r#"{"request":"POST / HTTP/1.1\r\nhost: x\r\nauthorization: <redacted>"#,
        ),
        (
            r#"{"request":"X-CSRF-Token: abc\r\nCookie: theme=dark; sid=hunter2\r\n"}"#,
            r#"{"request":"X-CSRF-Token: <redacted>"#,
        ),
        (
            r#"{"env":"DB_PASSWORD=abc\nMAIL_PASSWORD=\"two hunter2\" APP=x"}"#,
            r#"{"env":"DB_PASSWORD=<redacted> APP=x"}"#,
        ),
        (
            r#"{"env":"A_TOKEN=abc\nB=1\nC_SECRET='two hunter2' D=x"}"#,
            r#"{"env":"A_TOKEN=<redacted> D=x"}"#,
        ),
    ];
    let wrong = lines
        .iter()
        .map(|&(line, expected)| (line, expected, redactor.redact(line)))
        .filter(|(_, expected, redacted)| {
            redacted != expected || redactor.redact(redacted) != *redacted
        })
        .collect::<Vec<_>>();

    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn redaction_leaves_ordinary_text_unchanged() {
    let redactor = Redactor::default();
    let lines = [
        "",
        "\r\n\n",
        "visible\r\n日本語\nlast\r",
        "KEYBOARD=us nkey=n monkey=1 tokenizer=on",
        "Your password was changed.",
        "Enter the password:",
        r#"Undefined array key "password" in login.php:12"#,
        "Auth::user() and Token::create() returned null",
        r#"{"author":"ana","keys":[1,2]}"#,
        "[name:protected] => ana",
        "[name:User:private] => ana",
        r"path\uabcé=ana",
        "log[auth;user=ana",
        "log[auth&user=ana",
        "token[a.b] user=ana",
        "token%5Ba.b%5D user=ana",
        "%5Btoken user=ana",
        "https://example.test/a@b?page=2",
        "https://example.test?email=ana@example.test",
        "https://example.test#ana@example.test",
        r#"{"url":"https://example.test","email":"ana@example.test"}"#,
    ];

    assert_eq!(lines.map(|line| redactor.redact(line)), lines);
}

#[test]
fn redaction_reads_each_line_and_keeps_its_ending() {
    let redactor = Redactor::new("[hidden]");

    assert_eq!(
        redactor.redact("a=b\r\nauth=hunter2\r\nAuthorization: Bearer hunter2\nCookie: sid\r"),
        "a=b\r\nauth=[hidden]\r\nAuthorization: [hidden]\nCookie: [hidden]"
    );
}

#[test]
fn redaction_stays_fast_on_a_long_line() {
    let redactor = Redactor::default();

    // Reading any of these lines more than once per character takes minutes.
    for piece in [
        "a[",
        "[",
        "\\",
        "`",
        ":",
        "://",
        r":\/\/",
        "a:",
        "a: ",
        "a@://",
        "key ",
        "key\\",
        "key[",
        "key:",
        "key::",
        "key=",
        "key= ",
        "key=$",
        "key= a[",
        "key:A:private]",
        "key=\"\\",
        r"\nkey",
    ] {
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
