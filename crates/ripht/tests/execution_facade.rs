#![cfg(feature = "run")]

use std::error::Error;
use std::path::PathBuf;

use ripht::advanced::execution::SapiError;
use ripht::command::CommandExecutionError;
use ripht::execution::{ExecutionError as SapiExecutionError, WebRequest};
use ripht::{Engine, ExecutionError, run};

#[test]
fn overlapping_entry_has_one_facade_reason_code() {
    const CODE: &str = ExecutionError::ConcurrentEntry.code();

    let execution = ExecutionError::from(SapiExecutionError::WrongThread);
    let initialization = ExecutionError::from(SapiError::WrongThread);
    let command = ExecutionError::from(CommandExecutionError::Execution(
        SapiExecutionError::WrongThread,
    ));

    for error in [execution, initialization, command] {
        assert!(matches!(error, ExecutionError::ConcurrentEntry));
        assert_eq!(error.code(), CODE);
    }

    assert_eq!(CODE, "execution.concurrent_entry");
}

#[test]
fn other_failures_preserve_typed_sources() {
    let execution = ExecutionError::from(SapiExecutionError::ScriptNotFound(PathBuf::from(
        "missing.php",
    )));
    let lazy_initialization = ExecutionError::from(SapiExecutionError::Initialization(
        SapiError::InvalidSapiName("em\0bed".into()),
    ));
    let initialization = ExecutionError::from(SapiError::NotInitialized);
    let command_initialization = ExecutionError::from(CommandExecutionError::Execution(
        SapiExecutionError::Initialization(SapiError::InvalidPrettyName("bad\0name".into())),
    ));
    let command = ExecutionError::from(CommandExecutionError::InvalidOperand);

    assert!(matches!(execution, ExecutionError::Execution(_)));
    assert!(matches!(
        lazy_initialization,
        ExecutionError::Initialization(SapiError::InvalidSapiName(_))
    ));
    assert!(matches!(initialization, ExecutionError::Initialization(_)));
    assert!(matches!(
        command_initialization,
        ExecutionError::Initialization(SapiError::InvalidPrettyName(_))
    ));
    assert!(matches!(command, ExecutionError::Command(_)));
    assert!(
        execution
            .source()
            .and_then(|source| source.downcast_ref::<SapiExecutionError>())
            .is_some()
    );
    assert!(
        initialization
            .source()
            .and_then(|source| source.downcast_ref::<SapiError>())
            .is_some()
    );
    assert!(
        command
            .source()
            .and_then(|source| source.downcast_ref::<CommandExecutionError>())
            .is_some()
    );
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
        result.body_str().expect("UTF-8 body"),
        "{\"hello\":\"world\",\"engine\":\"ripht\"}\n"
    );
}

#[cfg(feature = "native-functions")]
#[test]
fn native_registration_is_available_from_advanced_execution() {
    fn accepts_function(_: ripht::advanced::execution::native::Function) {}
    fn accepts_arg_info(_: ripht::advanced::execution::native::ArgInfo) {}

    let _ = accepts_function;
    let _ = accepts_arg_info;
}
