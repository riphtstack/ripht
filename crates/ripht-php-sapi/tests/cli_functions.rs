//! php-cli's own functions, registered on request: each request defines
//! `PHP_CLI_PROCESS_TITLE` afresh, as php-cli does. Without a captured title
//! the constant is false and the title functions warn.
//!
//! Its own binary: configuration happens once per process.

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig, WebRequest};

#[test]
fn every_request_defines_the_process_title_constant_once() {
    RiphtSapi::configure(SapiConfig::new().cli_functions(true))
        .expect("configure precedes start");
    RiphtSapi::start().expect("the engine starts");

    let code = r#"var_dump(PHP_CLI_PROCESS_TITLE, function_exists("dl"), function_exists("fastcgi_finish_request"), @cli_get_process_title(), error_get_last()["message"] ?? null);"#;
    let expected = "bool(false)\nbool(true)\nbool(true)\nNULL\nstring(86) \"cli_get_process_title(): cli_get_process_title had an error: Not initialized correctly\"\n";
    for _ in 0..3 {
        let result =
            RiphtSapi::execute_cli(CliRequest::new().build_inline(code))
                .expect("the request runs");
        assert_eq!(result.body_string(), expected);
    }

    let directory = std::env::temp_dir()
        .join(format!("ripht-cli-functions-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let script = directory.join("index.php");
    std::fs::write(&script, "<?php var_dump(PHP_CLI_PROCESS_TITLE);").unwrap();
    let result = RiphtSapi::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the web request runs");
    let _ = std::fs::remove_dir_all(&directory);

    assert_eq!(result.body_string(), "bool(false)\n");
}
