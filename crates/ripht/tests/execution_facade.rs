#![cfg(feature = "run")]

use std::path::PathBuf;

use ripht::advanced::execution::SapiError;
use ripht::command::CommandExecutionError;
use ripht::execution::{ExecutionError as SapiExecutionError, WebRequest};
use ripht::{Engine, Error, run};

#[test]
fn overlapping_entry_has_one_facade_reason_code() {
    const CODE: &str = Error::ConcurrentEntry.code();

    let execution = Error::from(SapiExecutionError::WrongThread);
    let initialization = Error::from(SapiError::WrongThread);
    let command = Error::from(CommandExecutionError::Execution(
        SapiExecutionError::WrongThread,
    ));

    for error in [execution, initialization, command] {
        assert!(matches!(error, Error::ConcurrentEntry));
        assert_eq!(error.code(), CODE);
    }

    assert_eq!(CODE, "execution_concurrent_entry");
}

#[test]
fn other_failures_keep_their_typed_error() {
    let execution = Error::from(SapiExecutionError::ScriptNotFound(PathBuf::from(
        "missing.php",
    )));
    let lazy_initialization = Error::from(SapiExecutionError::Initialization(
        SapiError::InvalidSapiName("em\0bed".into()),
    ));
    let initialization = Error::from(SapiError::NotInitialized);
    let command = Error::from(CommandExecutionError::InvalidOperand);

    assert!(matches!(
        execution,
        Error::Execution(SapiExecutionError::ScriptNotFound(_))
    ));
    assert!(matches!(
        lazy_initialization,
        Error::Initialization(SapiError::InvalidSapiName(_))
    ));
    assert!(matches!(initialization, Error::Initialization(_)));
    assert!(matches!(command, Error::Command(_)));
}

#[test]
fn run_collects_the_buffered_php_result() {
    assert!(!Engine::is_initialized());

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/php/request.php");
    let request = WebRequest::get().build(script).expect("build PHP request");
    let result = run(request).expect("execute PHP script");

    assert!(Engine::is_initialized());
    assert_eq!(result.exit_status(), 0);
    assert_eq!(
        result.try_text().expect("UTF-8 body"),
        "{\"hello\":\"world\",\"engine\":\"ripht\"}\n"
    );
}

#[cfg(feature = "native")]
#[test]
fn native_registration_is_available_from_advanced_execution() {
    fn accepts_function(_: ripht::advanced::execution::native::Function) {}
    fn accepts_arg_info(_: ripht::advanced::execution::native::ArgInfo) {}

    let _ = accepts_function;
    let _ = accepts_arg_info;
}
