//! A native finishes the response through `Call::finish_current_request`.
//!
//! The first call ends the output buffers, sends the headers, and finishes the
//! response with `true`; the script keeps running, its later output is not
//! delivered, and a second call returns `false`. With the client gone, ending
//! the buffers stops the script, as `fastcgi_finish_request()` does.

use std::ffi::c_void;
use std::sync::{Arc, Once};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    AbortReason, Engine, ExecutionControl, ExecutionOptions, ResponseHeader,
    ResponseSink, SapiConfig, SinkResult, WebRequest,
};

static RETURNS_BOOL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Bool, 0)];

unsafe extern "C" fn zif_ripht_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` contains every panic.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |call| {
            Ok(PhpValue::Bool(call.finish_current_request()))
        })
    };
}

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo are process-lifetime statics, and the
        // handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_finish".as_ptr(),
                zif_ripht_finish,
                RETURNS_BOOL.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

fn start() {
    static CONFIGURED: Once = Once::new();
    CONFIGURED.call_once(|| {
        native::Registrations::new()
            .functions(functions())
            .configure(SapiConfig::new())
            .expect("configure precedes start");
    });
    Engine::start().expect("the engine starts");
}

#[test]
fn a_native_finishes_the_response_once_while_the_script_runs_on() {
    start();

    let directory = tempfile::Builder::new()
        .prefix("ripht-native-finish-")
        .tempdir()
        .unwrap();
    let returns = directory
        .path()
        .join("returns.json");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(
        &script,
        format!(
            "<?php header('X-Finished: yes'); ob_start(); echo 'buffered'; \
             $first = ripht_finish(); echo 'after'; $second = ripht_finish(); \
             file_put_contents({returns:?}, json_encode([$first, $second]));"
        ),
    )
    .unwrap();

    let result = Engine::execute(
        WebRequest::get()
            .build(&script)
            .unwrap(),
    )
    .expect("the request runs");
    let recorded = std::fs::read_to_string(&returns);

    assert_eq!(result.text(), "buffered");
    assert_eq!(result.header("X-Finished"), Some("yes"));
    assert_eq!(recorded.unwrap(), "[true,false]");
}

/// Reports the client gone once the first flush is delivered.
struct ClosesAfterFlush(Arc<ExecutionControl>);

impl ResponseSink for ClosesAfterFlush {
    fn send_headers(&mut self, _: u16, _: &[ResponseHeader]) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        self.0.mark_client_closed();
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _: AbortReason) {}
}

#[test]
fn a_native_finish_with_the_client_gone_stops_the_script() {
    start();

    let directory = tempfile::Builder::new()
        .prefix("ripht-native-finish-")
        .tempdir()
        .unwrap();
    let after = directory.path().join("after");
    let shutdown = directory
        .path()
        .join("shutdown");
    let script = directory
        .path()
        .join("index.php");
    std::fs::write(
        &script,
        format!(
            "<?php register_shutdown_function(static fn () => \
             file_put_contents({shutdown:?}, (string) connection_aborted())); \
             while (ob_get_level() > 0) {{ ob_end_flush(); }} \
             echo 'first'; flush(); ob_start(); echo 'buffered'; \
             ripht_finish(); file_put_contents({after:?}, 'ran on');"
        ),
    )
    .unwrap();
    let control = Arc::new(ExecutionControl::default());

    let report = Engine::execute_with_sink_and_options(
        WebRequest::get()
            .build(&script)
            .unwrap(),
        ClosesAfterFlush(Arc::clone(&control)),
        ExecutionOptions::default().control(control),
    )
    .expect("the request runs");

    assert!(report.client_closed);
    assert!(!after.exists(), "the script ran past the finish");
    assert_eq!(std::fs::read_to_string(&shutdown).unwrap(), "1");
    assert!(
        Engine::execute(
            WebRequest::get()
                .build(&script)
                .unwrap()
        )
        .is_ok(),
        "the next request runs"
    );
}
