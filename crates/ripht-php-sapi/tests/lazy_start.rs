use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ripht_php_sapi::{
    AbortReason, CliRequest, ExecutionContext, ExecutionError,
    ExecutionOptions, NoOpHooks, ResponseHeader, ResponseSink, RiphtSapi,
    SapiConfig, SapiError, SinkResult, WebRequest,
};

const CASE_ENV: &str = "RIPHT_LAZY_START_CASE";
const TEST_NAME: &str = "lazy_start_cases";
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

const CASES: &[&str] = &[
    "buffered_success",
    "missing_script",
    "executor_error",
    "execute_error",
    "execute_cli_error",
    "execute_cli_streaming_error",
    "execute_streaming_error",
    "execute_with_hooks_error",
    "execute_with_sink_error",
    "execute_with_sink_and_options_error",
    "cached_startup_error",
];

struct DiscardSink;

impl ResponseSink for DiscardSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        false
    }
}

fn script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php")
}

fn web_context() -> ExecutionContext {
    WebRequest::get()
        .build(script_path())
        .expect("hello fixture should build a valid web request")
}

fn cli_command() -> ripht_php_sapi::CliCommand {
    CliRequest::new().build_inline(b"echo 'started';".to_vec())
}

fn configure_invalid_sapi_name() {
    RiphtSapi::configure(SapiConfig::new().sapi_name("em\0bed"))
        .expect("configuration should be stored before startup validation");
}

fn assert_execution_initialization_error(error: ExecutionError) {
    match error {
        ExecutionError::Initialization(SapiError::InvalidSapiName(name)) => {
            assert_eq!(name, "em\0bed");
        }
        other => {
            panic!("expected the exact invalid SAPI name error, got {other:?}")
        }
    }
}

fn assert_sapi_initialization_error(error: SapiError) {
    match error {
        SapiError::InvalidSapiName(name) => assert_eq!(name, "em\0bed"),
        other => {
            panic!("expected the exact invalid SAPI name error, got {other:?}")
        }
    }
}

fn run_case(case: &str) {
    assert!(!RiphtSapi::is_initialized());

    match case {
        "buffered_success" => {
            let result = RiphtSapi::execute(web_context())
                .expect("cold buffered execution should start PHP");

            assert!(RiphtSapi::is_initialized());
            assert_eq!(result.exit_status(), 0);
            assert_eq!(result.body(), b"Hello from PHP!");
        }
        "missing_script" => {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/php_scripts/lazy_start_missing.php");
            assert!(!path.exists());

            let error = RiphtSapi::execute(ExecutionContext::script(&path))
                .expect_err("missing script should be rejected after startup");

            assert!(RiphtSapi::is_initialized());
            assert!(
                matches!(error, ExecutionError::ScriptNotFound(found) if found == path)
            );
            assert!(matches!(
                RiphtSapi::configure(SapiConfig::new()),
                Err(SapiError::AlreadyInitialized)
            ));
        }
        "executor_error" => {
            configure_invalid_sapi_name();

            let error = match RiphtSapi::executor() {
                Ok(_) => panic!(
                    "invalid startup configuration should refuse an executor"
                ),
                Err(error) => error,
            };

            assert_sapi_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute(web_context()).expect_err(
                "invalid startup configuration should refuse execute",
            );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_cli_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_cli(cli_command()).expect_err(
                "invalid startup configuration should refuse execute_cli",
            );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_cli_streaming_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_cli_streaming(cli_command(), |_| {})
                .expect_err(
                    "invalid startup configuration should refuse execute_cli_streaming",
                );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_streaming_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_streaming(web_context(), |_| {})
                .expect_err(
                    "invalid startup configuration should refuse execute_streaming",
                );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_with_hooks_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_with_hooks(web_context(), NoOpHooks)
                .expect_err(
                    "invalid startup configuration should refuse execute_with_hooks",
                );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_with_sink_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_with_sink(
                web_context(),
                DiscardSink,
            )
            .expect_err(
                "invalid startup configuration should refuse execute_with_sink",
            );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "execute_with_sink_and_options_error" => {
            configure_invalid_sapi_name();

            let error = RiphtSapi::execute_with_sink_and_options(
                web_context(),
                DiscardSink,
                ExecutionOptions::default(),
            )
            .expect_err(
                "invalid startup configuration should refuse execute_with_sink_and_options",
            );

            assert_execution_initialization_error(error);
            assert!(!RiphtSapi::is_initialized());
        }
        "cached_startup_error" => {
            configure_invalid_sapi_name();

            let first = RiphtSapi::execute_cli(cli_command())
                .expect_err("first startup attempt should preserve its cause");
            assert_execution_initialization_error(first);

            let second = RiphtSapi::execute_cli(cli_command()).expect_err(
                "second execution should return the cached startup cause",
            );
            assert_execution_initialization_error(second);

            let retry = RiphtSapi::start()
                .expect_err("retry should return the cached startup cause");
            assert_sapi_initialization_error(retry);

            assert!(!RiphtSapi::is_initialized());
            assert!(matches!(
                RiphtSapi::configure(SapiConfig::new()),
                Err(SapiError::AlreadyInitialized)
            ));
        }
        other => panic!("unknown lazy-start child case {other:?}"),
    }
}

fn run_child(case: &str) {
    let mut child = Command::new(
        std::env::current_exe()
            .expect("test executable path should be available"),
    )
    .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
    .env(CASE_ENV, case)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("lazy-start child should start");
    let started = Instant::now();

    loop {
        if child
            .try_wait()
            .expect("lazy-start child status should be readable")
            .is_some()
        {
            break;
        }

        if started.elapsed() >= CHILD_TIMEOUT {
            child
                .kill()
                .expect("timed-out lazy-start child should stop");
            let output = child
                .wait_with_output()
                .expect("timed-out lazy-start child should be reaped");

            panic!(
                "lazy-start case {case:?} exceeded {CHILD_TIMEOUT:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }

        thread::sleep(Duration::from_millis(10));
    }

    let output = child
        .wait_with_output()
        .expect("lazy-start child output should be readable");

    assert!(
        output.status.success(),
        "lazy-start case {case:?} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn lazy_start_cases() {
    if let Some(case) = std::env::var_os(CASE_ENV) {
        run_case(&case.to_string_lossy());
        return;
    }

    for case in CASES {
        run_child(case);
    }
}
