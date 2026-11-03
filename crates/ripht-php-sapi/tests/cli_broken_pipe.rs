//! A CLI request whose reader goes away stops, as php-cli does.
//!
//! php-cli answers a failed stdout write with exit status 255 and
//! `php_handle_aborted_connection`: the script ends unless it called
//! `ignore_user_abort(true)`, and its later output is discarded. A web request
//! whose client closed keeps running, as under php-fpm.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ripht_php_sapi::{
    AbortReason, CliRequest, ExecutionContext, ResponseHeader, ResponseSink,
    RiphtSapi, SinkResult, WebRequest,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir()
            .join(format!("ripht-broken-pipe-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory)
    }

    fn script(&self, source: &str) -> PathBuf {
        let marker = self.marker();
        let script = self.0.join("index.php");
        std::fs::write(
            &script,
            source.replace("MARKER", &format!("{marker:?}")),
        )
        .unwrap();
        script
    }

    fn marker(&self) -> PathBuf {
        self.0.join("marker")
    }

    fn reached(&self) -> Option<String> {
        std::fs::read_to_string(self.marker()).ok()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("stop");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = RiphtSapi::execute_streaming_fallible(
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
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("inline");
    let seen = Rc::new(RefCell::new(Vec::new()));
    let source = WRITES_AFTER
        .trim_start_matches("<?php ")
        .replace("MARKER", &format!("{:?}", scratch.marker()));

    let result = RiphtSapi::execute_cli_streaming_fallible(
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
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("ignore");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = RiphtSapi::execute_streaming_fallible(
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

    fn is_finished(&self) -> bool {
        false
    }
}

#[test]
fn a_refused_flush_stops_a_cli_script() {
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("flush");

    let report = RiphtSapi::execute_with_sink(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesFlush::default(),
    )
    .unwrap();

    // php-cli's `sapi_cli_flush` leaves the exit status as the script had it.
    assert_eq!(report.exit_status, 0);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_closed_web_client_leaves_the_script_running() {
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("web");
    let seen = Rc::new(RefCell::new(Vec::new()));

    let result = RiphtSapi::execute_streaming_fallible(
        WebRequest::get()
            .build(scratch.script(WRITES_AFTER))
            .unwrap(),
        closed_reader(&seen),
    )
    .unwrap();

    assert_eq!(result.exit_status(), 0);
    assert!(scratch.reached().is_some(), "the web script stopped");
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

    fn is_finished(&self) -> bool {
        false
    }
}

#[test]
fn refused_headers_stop_a_cli_script() {
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("headers");

    let report = RiphtSapi::execute_with_sink(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesHeaders,
    )
    .unwrap();

    assert_eq!(report.exit_status, 255);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_host_reporting_its_reader_gone_stops_a_cli_script() {
    RiphtSapi::start().unwrap();
    let scratch = Scratch::new("control");
    let control =
        std::sync::Arc::new(ripht_php_sapi::ExecutionControl::default());
    control.mark_client_closed();

    let report = RiphtSapi::execute_with_sink_and_options(
        cli(&scratch.script(WRITES_AFTER)),
        RefusesHeaders,
        ripht_php_sapi::ExecutionOptions::with_control(control),
    )
    .unwrap();

    assert_eq!(report.exit_status, 255);
    assert_eq!(scratch.reached(), None);
}

#[test]
fn a_closed_reader_stops_phpinfo() {
    RiphtSapi::start().unwrap();
    let chunks = Rc::new(RefCell::new(0_usize));
    let counted = Rc::clone(&chunks);

    let result = RiphtSapi::execute_cli_streaming_fallible(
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
