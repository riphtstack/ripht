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
