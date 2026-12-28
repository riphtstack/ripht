//! A CLI request whose reader goes away stops, as php-cli does.
//!
//! php-cli answers a failed stdout write with exit status 255 and
//! `php_handle_aborted_connection`: the script ends unless it called
//! `ignore_user_abort(true)`, and its later output is discarded. A web request
//! whose client closed stops the same way with its exit status unchanged
//! (`client_disconnect.rs`).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use tempfile::TempDir;

use ripht_php_sapi::{
    AbortReason, CliRequest, Engine, ExecutionContext, ExecutionError,
    ResponseHeader, ResponseSink, SinkResult, WebRequest,
};

struct Scratch(TempDir);

impl Scratch {
    fn new(name: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(&format!("ripht-broken-pipe-{name}-"))
                .tempdir()
                .unwrap(),
        )
    }

    fn script(&self, source: &str) -> PathBuf {
        let marker = self.marker();
        let script = self
            .0
            .path()
            .join("index.php");
        std::fs::write(
            &script,
            source.replace("MARKER", &format!("{marker:?}")),
        )
        .unwrap();
        script
    }

    fn marker(&self) -> PathBuf {
        self.0.path().join("marker")
    }

    fn reached(&self) -> Option<String> {
        std::fs::read_to_string(self.marker()).ok()
    }
}

fn cli(script: &Path) -> ExecutionContext {
    CliRequest::new()
        .build(script)
        .unwrap()
}

/// Accepts nothing: the reader is gone before the first chunk.
fn closed_reader(
    seen: &Rc<RefCell<Vec<u8>>>,
) -> impl FnMut(&[u8]) -> SinkResult + 'static {
    let seen = Rc::clone(seen);
    move |chunk| {
        seen.borrow_mut()
            .extend_from_slice(chunk);
        SinkResult::Closed
    }
}

const WRITES_AFTER: &str = "<?php echo 'first'; flush(); echo 'second'; \
     file_put_contents(MARKER, (string) connection_status());";

#[test]
fn a_closed_reader_stops_a_cli_script_with_255() {
    Engine::start().unwrap();
    let scratch = Scratch::new("stop");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = Engine::execute_streaming_fallible(
        cli(&scratch.script(WRITES_AFTER)),
        closed_reader(&seen),
    )
    .unwrap();

    assert_eq!(result.exit_status(), 255);
    assert_eq!(
        scratch.reached(),
        None,
        "the script ran past the failed write"
    );
    assert_eq!(&*seen.borrow(), b"first");
}

#[test]
fn a_closed_reader_stops_an_inline_cli_command() {
    Engine::start().unwrap();
    let scratch = Scratch::new("inline");
    let seen = Rc::new(RefCell::new(Vec::new()));
    let source = WRITES_AFTER
        .trim_start_matches("<?php ")
        .replace("MARKER", &format!("{:?}", scratch.marker()));

    let result = Engine::execute_cli_streaming_fallible(
        CliRequest::new().build_inline(source),
        closed_reader(&seen),
    )
    .unwrap();

    assert_eq!(result.exit_status(), 255);
    assert_eq!(scratch.reached(), None);
    assert_eq!(&*seen.borrow(), b"first");
}

#[test]
fn ignore_user_abort_runs_on_with_its_output_discarded() {
    Engine::start().unwrap();
    let scratch = Scratch::new("ignore");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = Engine::execute_streaming_fallible(
        cli(&scratch.script(&WRITES_AFTER.replacen(
            "<?php ",
            "<?php ignore_user_abort(true); ",
            1,
        ))),
        closed_reader(&seen),
    )
    .unwrap();

    assert_eq!(result.exit_status(), 255);
    // `connection_status()` is `CONNECTION_ABORTED`.
    assert_eq!(scratch.reached().as_deref(), Some("1"));
    assert_eq!(&*seen.borrow(), b"first");
}

/// PHP prints the warning about the value before the script runs.
#[test]
fn a_closed_reader_refuses_a_setting_that_warns() {
    Engine::start().unwrap();
    let scratch = Scratch::new("setting");
    let seen = Rc::new(RefCell::new(Vec::new()));
    let request = CliRequest::new()
        .ini("date.timezone", "Nowhere/Land")
        .build(scratch.script(WRITES_AFTER))
        .unwrap();

    let refused =
        Engine::execute_streaming_fallible(request, closed_reader(&seen));

    assert!(
        matches!(refused, Err(ExecutionError::IniOverrideFailed { .. })),
        "{refused:?}"
    );
    assert_eq!(scratch.reached(), None);

    let next = Engine::execute(cli(&scratch.script("<?php echo 'next';")));
    assert_eq!(next.unwrap().text(), "next");
}

/// Takes every chunk and refuses every flush.
#[derive(Default)]
struct RefusesFlush {
    aborted: bool,
}

impl ResponseSink for RefusesFlush {
    fn send_headers(&mut self, _: u16, _: &[ResponseHeader]) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Closed
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _: AbortReason) {
        self.aborted = true;
    }
}

#[test]
fn a_refused_flush_stops_a_cli_script() {
    Engine::start().unwrap();
    let scratch = Scratch::new("flush");

    let report = Engine::execute_with_sink(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesFlush::default(),
    )
    .unwrap();

    // php-cli's `sapi_cli_flush` leaves the exit status as the script had it.
    assert_eq!(report.exit_status, 0);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_closed_web_client_stops_the_script_without_255() {
    Engine::start().unwrap();
    let scratch = Scratch::new("web");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = Engine::execute_streaming_fallible(
        WebRequest::get()
            .build(scratch.script(WRITES_AFTER))
            .unwrap(),
        closed_reader(&seen),
    )
    .unwrap();

    assert_eq!(result.exit_status(), 0);
    assert_eq!(scratch.reached(), None, "the web script ran on");
    assert_eq!(&*seen.borrow(), b"first");
}

/// Takes every chunk and refuses the headers.
struct RefusesHeaders;

impl ResponseSink for RefusesHeaders {
    fn send_headers(&mut self, _: u16, _: &[ResponseHeader]) -> SinkResult {
        SinkResult::Closed
    }

    fn write(&mut self, _: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _: AbortReason) {}
}

#[test]
fn refused_headers_stop_a_cli_script() {
    Engine::start().unwrap();
    let scratch = Scratch::new("headers");

    let report = Engine::execute_with_sink(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesHeaders,
    )
    .unwrap();

    assert_eq!(report.exit_status, 255);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_host_reporting_its_reader_gone_stops_a_cli_script() {
    Engine::start().unwrap();
    let scratch = Scratch::new("control");
    let control =
        std::sync::Arc::new(ripht_php_sapi::ExecutionControl::default());
    control.mark_client_closed();

    let report = Engine::execute_with_sink_and_options(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesHeaders,
        ripht_php_sapi::ExecutionOptions::default().control(control),
    )
    .unwrap();

    assert_eq!(report.exit_status, 255);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_closed_reader_stops_phpinfo() {
    Engine::start().unwrap();
    let chunks = Rc::new(RefCell::new(0_usize));
    let counted = Rc::clone(&chunks);

    let result = Engine::execute_cli_streaming_fallible(
        CliRequest::new().build_info(),
        move |_| {
            *counted.borrow_mut() += 1;
            SinkResult::Closed
        },
    )
    .unwrap();

    assert_eq!(result.exit_status(), 255);
    assert_eq!(*chunks.borrow(), 1);
}

/// Set on the child whose stderr has no reader.
const NO_STDERR_READER: &str = "RIPHT_TEST_NO_STDERR_READER";

#[test]
fn a_message_php_logs_is_kept_when_stderr_has_no_reader() {
    if std::env::var_os(NO_STDERR_READER).is_some() {
        Engine::start().unwrap();
        let scratch = Scratch::new("stderr");
        let result = Engine::execute(cli(
            &scratch.script("<?php error_log('kept'); echo 'ran on';")
        ))
        .unwrap();
        let messages: Vec<_> = result
            .messages()
            .map(|message| message.message.as_str())
            .collect();

        assert_eq!(messages, ["kept"]);
        assert_eq!(result.text(), "ran on");
        assert_eq!(result.callback_panics(), [""; 0]);
        return;
    }

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_message_php_logs_is_kept_when_stderr_has_no_reader",
            "--nocapture",
        ])
        .env(NO_STDERR_READER, "1")
        .stderr(writer)
        .output()
        .unwrap();

    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}
