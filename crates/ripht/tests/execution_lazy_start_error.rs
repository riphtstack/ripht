#![cfg(feature = "run")]

use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ripht::advanced::execution::{SapiConfig, SapiError};
use ripht::command::{CommandAction, CommandExecutionError};
use ripht::execution::ExecutionError as SapiExecutionError;
use ripht::execution::WebRequest;
use ripht::{Engine, ExecutionError, run};

const CASE_ENV: &str = "RIPHT_FACADE_LAZY_START_CASE";
const TEST_NAME: &str = "facade_lazy_start_error_cases";
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);
const CASES: &[&str] = &["run_error", "prepared_command_error"];

fn configure_invalid_sapi_name() {
    Engine::configure(SapiConfig::new().sapi_name("em\0bed"))
        .expect("configuration should be accepted before startup validation");
}

fn assert_facade_initialization_error(error: ExecutionError) {
    match error {
        ExecutionError::Initialization(SapiError::InvalidSapiName(name)) => {
            assert_eq!(name, "em\0bed");
        }
        other => panic!("expected the exact invalid SAPI name error, got {other:?}"),
    }
}

fn run_case(case: &str) {
    assert!(!Engine::is_initialized());

    match case {
        "run_error" => {
            configure_invalid_sapi_name();

            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/php/request.php");
            let request = WebRequest::get()
                .build(script)
                .expect("request should be valid independently of engine startup");
            let error =
                run(request).expect_err("invalid startup configuration should refuse execution");

            assert_facade_initialization_error(error);
            assert!(!Engine::is_initialized());
        }
        "prepared_command_error" => {
            let action = CommandAction::Inline {
                code: "echo 'never reached';".into(),
                arguments: Vec::new(),
            };
            let working_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let prepared = action
                .prepare(&working_dir)
                .expect("inline command should prepare without starting PHP");

            assert!(!Engine::is_initialized());
            configure_invalid_sapi_name();

            let command_error = prepared
                .execute_to_writer(io::sink())
                .expect_err("invalid startup configuration should refuse the command");

            match &command_error {
                CommandExecutionError::Execution(SapiExecutionError::Initialization(
                    SapiError::InvalidSapiName(name),
                )) => assert_eq!(name, "em\0bed"),
                other => panic!(
                    "expected the command to preserve the exact initialization error, got {other:?}"
                ),
            }

            assert_facade_initialization_error(ExecutionError::from(command_error));
            assert!(!Engine::is_initialized());
        }
        other => panic!("unknown facade lazy-start child case {other:?}"),
    }
}

fn run_child(case: &str) {
    let mut child =
        Command::new(std::env::current_exe().expect("test executable path should be available"))
            .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
            .env(CASE_ENV, case)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("facade lazy-start child should start");
    let started = Instant::now();

    loop {
        if child
            .try_wait()
            .expect("facade lazy-start child status should be readable")
            .is_some()
        {
            break;
        }

        if started.elapsed() >= CHILD_TIMEOUT {
            child
                .kill()
                .expect("timed-out facade lazy-start child should stop");
            let output = child
                .wait_with_output()
                .expect("timed-out facade lazy-start child should be reaped");

            panic!(
                "facade lazy-start case {case:?} exceeded {CHILD_TIMEOUT:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }

        thread::sleep(Duration::from_millis(10));
    }

    let output = child
        .wait_with_output()
        .expect("facade lazy-start child output should be readable");

    assert!(
        output.status.success(),
        "facade lazy-start case {case:?} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn facade_lazy_start_error_cases() {
    if let Some(case) = std::env::var_os(CASE_ENV) {
        run_case(&case.to_string_lossy());
        return;
    }

    for case in CASES {
        run_child(case);
    }
}
