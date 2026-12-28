use super::*;
use std::path::PathBuf;

#[test]
fn a_missing_script_is_a_web_error_for_a_web_request() {
    let script_path = PathBuf::from("/definitely/does/not/exist/script.php");

    let error = PhpSapiAdapter::build(WebRequest::get(), &script_path)
        .expect_err("the script does not exist");

    assert!(matches!(
        error,
        AdapterError::Web(WebRequestError::ScriptNotFound(path))
            if path == script_path
    ));
}

#[test]
fn a_missing_script_is_a_cli_error_for_a_cli_request() {
    let script_path = PathBuf::from("/definitely/does/not/exist/script.php");

    let error = PhpSapiAdapter::build(CliRequest::new(), &script_path)
        .expect_err("the script does not exist");

    assert!(matches!(
        error,
        AdapterError::Cli(CliRequestError::ScriptNotFound(path))
            if path == script_path
    ));
}

#[cfg(feature = "tracing")]
#[test]
fn log_lines_give_the_path_and_the_argument_count() {
    let script_path = crate::php_script_path("hello.php");
    let log = tempfile::NamedTempFile::new().expect("log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(std::sync::Mutex::new(
            log.reopen()
                .expect("log writer"),
        ))
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        WebRequest::get()
            .uri("http://ana:abc@example.test/reset?token=abc")
            .build(&script_path)
            .expect("web request");
        CliRequest::new()
            .arg("abc")
            .build(&script_path)
            .expect("CLI request");
    });

    let log = std::fs::read_to_string(log.path()).expect("log text");

    assert!(log.contains("method=GET path=Some(\"/reset\")\n"), "{log}");
    assert!(log.contains("hello.php arg_count=1\n"), "{log}");
}
