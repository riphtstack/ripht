//! `PHP_AUTH_USER`, `PHP_AUTH_PW` and `PHP_AUTH_DIGEST`, which PHP reads from
//! an `Authorization` header.

use ripht_php_sapi::{CliRequest, Engine, ExecutionContext, WebRequest};

const SCRIPT: &str = "<?php
echo json_encode(array_map(
    fn ($name) => $_SERVER[$name] ?? null,
    ['PHP_AUTH_USER', 'PHP_AUTH_PW', 'PHP_AUTH_DIGEST'],
));";

/// Each header value, and what stock `php -S` sets for it.
const HEADERS: [(&str, &str); 9] = [
    ("Basic dXNlcjpwYXNz", r#"["user","pass",null]"#),
    ("basic dXNlcjpwYTpzcw==", r#"["user","pa:ss",null]"#),
    ("Basic dXNlcjo=", r#"["user",null,null]"#),
    ("Basic OnBhc3M=", r#"["","pass",null]"#),
    ("Basic dXNlcg==", "[null,null,null]"),
    ("Basic !!!", "[null,null,null]"),
    ("Basic", "[null,null,null]"),
    (
        "Digest username=\"user\"",
        r#"[null,null,"username=\"user\""]"#,
    ),
    ("Bearer dXNlcjpwYXNz", "[null,null,null]"),
];

fn printed(request: ExecutionContext) -> String {
    let result = Engine::execute(request).expect("the request runs");

    assert_eq!(result.callback_panics(), [""; 0]);
    result.text()
}

#[test]
fn a_web_request_reads_its_own_authorization_header() {
    let directory = tempfile::tempdir().expect("script directory");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(&script, SCRIPT).expect("write the script");
    let build = |request: WebRequest| {
        request
            .build(&script)
            .expect("a request")
    };

    for (header, expected) in HEADERS {
        assert_eq!(
            printed(build(WebRequest::get().header("Authorization", header))),
            expected,
            "{header}"
        );
        assert_eq!(
            printed(build(WebRequest::get())),
            "[null,null,null]",
            "a request without the header, after {header}"
        );
    }
}

#[test]
fn a_cli_request_reads_no_authorization_header() {
    let directory = tempfile::tempdir().expect("script directory");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(&script, SCRIPT).expect("write the script");
    let request = CliRequest::new()
        .build(&script)
        .expect("a request")
        .var("HTTP_AUTHORIZATION", "Basic dXNlcjpwYXNz");

    assert_eq!(printed(request), "[null,null,null]");
}
