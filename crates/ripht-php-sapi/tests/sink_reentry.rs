//! PHP code that runs inside a sink's or a hook's own call.
//!
//! A sink that changes a setting makes PHP warn, and the script's error
//! handler then writes, flushes or finishes the response the sink is still
//! busy with. The host's code never sees a call begin inside its own.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ripht_php_sapi::{
    AbortReason, Engine, ExecutionContext, ExecutionHooks, ResponseHeader,
    ResponseSink, SinkResult, WebRequest,
};

fn request(directory: &tempfile::TempDir, script: &str) -> ExecutionContext {
    let path = directory
        .path()
        .join("index.php");
    std::fs::write(&path, script).expect("write the script");

    WebRequest::get()
        .build(path)
        .expect("a request")
}

/// Sets a time zone PHP does not know, whose warning runs the script's error
/// handler.
fn run_the_error_handler() {
    Engine::set_ini("date.timezone", "Nowhere/Land")
        .expect_err("PHP does not know the time zone");
}

/// Records each call as it ends, and runs the script's error handler inside
/// the first write.
#[derive(Default)]
struct Recorder {
    calls: Rc<RefCell<Vec<String>>>,
    ran_handler: bool,
    /// How many writes panic, from the first on.
    failing_writes: usize,
}

impl Recorder {
    fn record(&mut self, call: String) -> SinkResult {
        if call.starts_with("write") {
            if !self.ran_handler {
                self.ran_handler = true;
                run_the_error_handler();
            }
            if self.failing_writes > 0 {
                self.failing_writes -= 1;
                panic!("the sink's own failure");
            }
        }
        self.calls
            .borrow_mut()
            .push(call);
        SinkResult::Continue
    }
}

impl ResponseSink for Recorder {
    fn send_headers(
        &mut self,
        status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        self.record(format!("headers {status}"))
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.record(format!("write {}", String::from_utf8_lossy(bytes)))
    }

    fn flush(&mut self) -> SinkResult {
        self.record("flush".to_owned())
    }

    fn finish(&mut self) -> SinkResult {
        self.record("finish".to_owned())
    }

    fn abort(&mut self, reason: AbortReason) {
        self.record(format!("abort {reason:?}"));
    }
}

fn sink_calls(script: &str) -> Vec<String> {
    let directory = tempfile::tempdir().expect("script directory");
    let sink = Recorder::default();
    let calls = Rc::clone(&sink.calls);

    let report = Engine::execute_with_sink(request(&directory, script), sink)
        .expect("the request runs");

    assert_eq!(report.callback_panics, [""; 0]);
    calls.take()
}

#[test]
fn output_written_inside_a_sinks_write_follows_that_write() {
    assert_eq!(
        sink_calls(
            "<?php
            set_error_handler(function () { echo 'handled'; flush(); return true; });
            register_shutdown_function(function () { echo 'body'; echo 'end'; });"
        ),
        [
            "headers 200",
            "write body",
            "write handled",
            "flush",
            "write end",
            "finish",
        ]
    );
}

/// Output that waits when a write panics is delivered in order, and a write
/// that panics again costs only its own bytes.
#[test]
fn output_written_inside_a_write_that_panics_comes_before_the_next_step() {
    for (failing_writes, output, delivered) in [
        (
            1,
            "echo 'one'; echo 'two';",
            &["write handled", "flush", "write two", "finish"][..],
        ),
        (1, "echo 'one';", &["write handled", "flush", "finish"]),
        (2, "echo 'one';", &["flush", "finish"]),
        (
            2,
            "echo 'one'; fastcgi_finish_request(); echo 'late';",
            &["flush", "finish"],
        ),
        (2, "echo 'one'; flush();", &["flush", "flush", "finish"]),
    ] {
        let directory = tempfile::tempdir().expect("script directory");
        let sink = Recorder {
            failing_writes,
            ..Recorder::default()
        };
        let calls = Rc::clone(&sink.calls);

        let report = Engine::execute_with_sink(
            request(
                &directory,
                &format!(
                    "<?php
                    set_error_handler(function () {{ echo 'handled'; flush(); return true; }});
                    {output}"
                ),
            ),
            sink,
        )
        .expect("the request runs");

        assert_eq!(
            report.callback_panics,
            vec!["ripht_sapi_ub_write"; failing_writes],
            "{output}"
        );
        assert_eq!(calls.borrow()[0], "headers 200");
        assert_eq!(
            calls.borrow()[1..],
            *delivered,
            "{failing_writes} failing: {output}"
        );
    }
}

/// A fiber that left the sink's write would come back to it after another write
/// had begun.
#[test]
fn an_error_handler_inside_a_sinks_write_cannot_switch_fibers() {
    let directory = tempfile::tempdir().expect("script directory");
    let sink = Recorder::default();
    let calls = Rc::clone(&sink.calls);

    Engine::execute_with_sink(
        request(
            &directory,
            "<?php
            set_error_handler(function () {
                try { Fiber::suspend(); } catch (FiberError $error) { echo $error->getMessage(); }
                return true;
            });
            $fiber = new Fiber(function () { echo 'one'; });
            $fiber->start();
            echo $fiber->isTerminated() ? 'ended' : 'suspended';",
        ),
        sink,
    )
    .expect("the request runs");

    assert_eq!(
        calls.take(),
        [
            "headers 200",
            "write one",
            "write Cannot switch fibers in current execution context",
            "write ended",
            "finish",
        ]
    );
}

#[test]
fn a_response_finished_inside_a_sinks_write_ends_after_that_write() {
    assert_eq!(
        sink_calls(
            "<?php
            set_error_handler(function () {
                echo 'handled';
                echo fastcgi_finish_request() ? 'late' : 'refused';
                return true;
            });
            register_shutdown_function(function () { echo 'body'; echo 'end'; });"
        ),
        ["headers 200", "write body", "write handled", "finish"]
    );
}

/// The hook that runs the script's error handler.
#[derive(Clone, Copy, PartialEq)]
enum Hook {
    Flush,
    ScriptExecuted,
}

/// Counts the flushes it is told of.
struct Flushes {
    running_handler: Option<Hook>,
    count: Rc<Cell<u32>>,
}

impl Flushes {
    fn reached(&mut self, hook: Hook) {
        if self.running_handler == Some(hook) {
            self.running_handler = None;
            run_the_error_handler();
        }
    }
}

impl ExecutionHooks for Flushes {
    fn on_flush(&mut self) {
        self.reached(Hook::Flush);
        self.count
            .set(self.count.get() + 1);
    }

    fn on_script_executed(&mut self, _success: bool) {
        self.reached(Hook::ScriptExecuted);
    }
}

#[test]
fn a_flush_inside_a_hook_reaches_the_flush_hook_after_it() {
    for (hook, output) in [
        (Hook::Flush, "bodyhandledend"),
        (Hook::ScriptExecuted, "handledbodyend"),
    ] {
        let directory = tempfile::tempdir().expect("script directory");
        let count = Rc::new(Cell::new(0));
        let result = Engine::execute_with_hooks(
            request(
                &directory,
                "<?php
                set_error_handler(function () { echo 'handled'; flush(); return true; });
                register_shutdown_function(function () { echo 'body'; flush(); echo 'end'; });",
            ),
            Flushes {
                running_handler: Some(hook),
                count: Rc::clone(&count),
            },
        )
        .expect("the request runs");

        assert_eq!(result.callback_panics(), [""; 0]);
        assert_eq!(count.get(), 2);
        assert_eq!(result.text(), output);
    }
}

/// PHP warns about a name nested too deep while it fills `$_SERVER`.
#[test]
fn output_written_while_server_variables_register_is_delivered() {
    let directory = tempfile::tempdir().expect("script directory");
    std::fs::write(
        directory
            .path()
            .join("server.php"),
        "<?php echo $_SERVER['HTTP_AFTER'];",
    )
    .expect("write the included script");
    let path = directory
        .path()
        .join("index.php");
    std::fs::write(
        &path,
        "<?php
        ini_set('display_errors', '0');
        set_error_handler(function () { echo 'handled '; flush(); return true; });
        include __DIR__ . '/server.php';",
    )
    .expect("write the script");
    let result = Engine::execute(
        WebRequest::get()
            .header("Nested[a]", "value")
            .header("After", "read")
            .ini("max_input_nesting_level", "0")
            .build(path)
            .expect("a request"),
    )
    .expect("the request runs");

    assert_eq!(result.callback_panics(), [""; 0]);
    assert_eq!(result.text(), "handled read");
}
