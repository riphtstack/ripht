//! A web request whose client is gone stops at its next output attempt, as
//! php-fpm's does: `php_handle_aborted_connection` sets `connection_aborted()`,
//! disables output, and ends the script unless it set `ignore_user_abort`.
//!
//! `client_disconnect.php` appends one JSON record per checkpoint; the sink
//! and the request's [`ExecutionControl`] decide when the client goes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tempfile::TempDir;

use ripht_php_sapi::{
    AbortReason, Engine, ExecutionControl, ExecutionOptions, ExecutionReport,
    ResponseHeader, ResponseSink, SinkResult, WebRequest,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Headers,
    Write(usize),
    Flush,
    Finish,
    Abort(AbortReason),
}

/// When the client goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disconnect {
    /// The host reports it gone once the first flush is delivered.
    AfterFirstFlush,
    /// The sink refuses the second body write as closed.
    ClosedOnSecondWrite,
    /// The sink fails the second body write.
    FailsSecondWrite,
    /// The sink fails the second body write, and the host then reports the
    /// client gone.
    FailsSecondWriteThenCloses,
    /// The sink refuses the headers as closed.
    ClosedHeaders,
    /// The host reports it gone while the sink ends the response.
    DuringFinish,
    /// The harness reports it gone after `fastcgi_finish_request()` returned.
    AfterFinish,
}

struct DisconnectSink {
    events: Arc<Mutex<Vec<Event>>>,
    control: Arc<ExecutionControl>,
    disconnect: Disconnect,
    writes: usize,
    flushes: usize,
    finished: bool,
}

impl DisconnectSink {
    fn push(&self, event: Event) {
        self.events
            .lock()
            .unwrap()
            .push(event);
    }
}

impl ResponseSink for DisconnectSink {
    fn send_headers(&mut self, _: u16, _: &[ResponseHeader]) -> SinkResult {
        self.push(Event::Headers);
        if self.disconnect == Disconnect::ClosedHeaders {
            return SinkResult::Closed;
        }
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.writes += 1;
        self.push(Event::Write(bytes.len()));
        match (self.disconnect, self.writes) {
            (Disconnect::ClosedOnSecondWrite, 2) => SinkResult::Closed,
            (Disconnect::FailsSecondWrite, 2) => SinkResult::Abort,
            (Disconnect::FailsSecondWriteThenCloses, 2) => {
                self.control
                    .mark_client_closed();
                SinkResult::Abort
            }
            _ => SinkResult::Continue,
        }
    }

    fn flush(&mut self) -> SinkResult {
        self.flushes += 1;
        self.push(Event::Flush);
        if self.disconnect == Disconnect::AfterFirstFlush && self.flushes == 1 {
            self.control
                .mark_client_closed();
        }
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        self.push(Event::Finish);
        if self.disconnect == Disconnect::DuringFinish {
            self.control
                .mark_client_closed();
        }
        SinkResult::Continue
    }

    fn abort(&mut self, reason: AbortReason) {
        self.push(Event::Abort(reason));
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

struct Run {
    report: ExecutionReport,
    records: Vec<Value>,
    events: Vec<Event>,
    control: Arc<ExecutionControl>,
}

impl Run {
    fn record(&self, phase: &str) -> Option<&Value> {
        self.records
            .iter()
            .find(|record| record["phase"] == phase)
    }

    fn reached(&self, phase: &str) -> bool {
        self.record(phase).is_some()
    }

    fn aborted_at(&self, phase: &str) -> i64 {
        self.record(phase)
            .and_then(|record| record["aborted"].as_i64())
            .unwrap_or_else(|| panic!("no {phase} record: {:?}", self.records))
    }

    fn iterations(&self) -> Vec<i64> {
        self.records
            .iter()
            .filter(|record| record["phase"] == "iteration")
            .filter_map(|record| record["step"].as_i64())
            .collect()
    }

    fn never_aborted(&self) -> bool {
        self.records
            .iter()
            .all(|record| record["aborted"] == 0)
    }

    /// What reached the sink after its first flush.
    fn delivered_after_first_flush(&self) -> Vec<&Event> {
        self.events
            .iter()
            .skip_while(|event| **event != Event::Flush)
            .skip(1)
            .filter(|event| !matches!(event, Event::Abort(_)))
            .collect()
    }

    fn writes_after_finish(&self) -> usize {
        self.events
            .iter()
            .skip_while(|event| **event != Event::Finish)
            .filter(|event| matches!(event, Event::Write(_) | Event::Flush))
            .count()
    }
}

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/client_disconnect.php")
}

/// Closes `control` once the script recorded its finish, then tells the
/// script through `closed`.
fn close_after_finish(
    record: PathBuf,
    closed: PathBuf,
    control: Arc<ExecutionControl>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for _ in 0..10_000 {
            let finished = std::fs::read_to_string(&record)
                .is_ok_and(|records| records.contains(r#""phase":"finish""#));
            if finished {
                control.mark_client_closed();
                std::fs::write(&closed, "").unwrap();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    })
}

fn run(query: &str, disconnect: Disconnect) -> Run {
    Engine::start().unwrap();
    let directory = TempDir::with_prefix("ripht-client-disconnect-").unwrap();
    let record = directory
        .path()
        .join("record.jsonl");
    let closed = directory
        .path()
        .join("closed");
    let events = Arc::new(Mutex::new(Vec::new()));
    let control = Arc::new(ExecutionControl::default());

    let mut request = WebRequest::get()
        .uri(format!("/client_disconnect.php?{query}"))
        .env("RIPHT_DISCONNECT_RECORD", path_text(&record));
    let mut closer = None;
    if disconnect == Disconnect::AfterFinish {
        request = request.env("RIPHT_DISCONNECT_CLOSED", path_text(&closed));
        closer = Some(close_after_finish(
            record.clone(),
            closed,
            Arc::clone(&control),
        ));
    }

    let report = Engine::execute_with_sink_and_options(
        request
            .build(script())
            .unwrap(),
        DisconnectSink {
            events: Arc::clone(&events),
            control: Arc::clone(&control),
            disconnect,
            writes: 0,
            flushes: 0,
            finished: false,
        },
        ExecutionOptions::default().control(Arc::clone(&control)),
    )
    .unwrap();
    if let Some(closer) = closer {
        closer.join().unwrap();
    }

    let records = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let events = events.lock().unwrap().clone();

    Run {
        report,
        records,
        events,
        control,
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy()
        .into_owned()
}

#[test]
fn a_closed_client_stops_the_script_at_its_next_write() {
    let run = run("mode=loop", Disconnect::AfterFirstFlush);

    assert_eq!(run.iterations(), [1], "{:?}", run.records);
    assert!(!run.reached("end"));
    assert_eq!(run.aborted_at("shutdown"), 1);
    assert!(run.report.client_closed);
    assert_eq!(run.delivered_after_first_flush(), Vec::<&Event>::new());
}

#[test]
fn a_write_the_sink_refuses_as_closed_stops_the_script() {
    let run = run("mode=loop", Disconnect::ClosedOnSecondWrite);

    assert_eq!(run.iterations(), [1], "{:?}", run.records);
    assert!(!run.reached("end"));
    assert_eq!(run.aborted_at("shutdown"), 1);
    assert!(run.report.client_closed);
}

#[test]
fn ignore_user_abort_runs_on_with_output_disabled() {
    let run = run("mode=loop&keep=1", Disconnect::AfterFirstFlush);

    assert_eq!(run.iterations(), [1, 2, 3, 4, 5]);
    assert_eq!(run.aborted_at("end"), 1);
    assert_eq!(run.aborted_at("shutdown"), 1);
    assert_eq!(run.delivered_after_first_flush(), Vec::<&Event>::new());
}

#[test]
fn a_refused_drain_in_fastcgi_finish_request_stops_the_script() {
    let run = run("mode=drain", Disconnect::AfterFirstFlush);

    assert!(!run.reached("finish"), "{:?}", run.records);
    assert!(!run.reached("end"));
    assert_eq!(run.aborted_at("shutdown"), 1);
}

#[test]
fn a_refused_drain_with_ignore_user_abort_returns_false_and_runs_on() {
    let run = run("mode=drain&keep=1", Disconnect::AfterFirstFlush);

    assert_eq!(run.record("finish").unwrap()["finished"], false);
    assert_eq!(run.aborted_at("finish"), 1);
    assert!(run.reached("end"));
}

#[test]
fn a_failed_terminal_finish_returns_false_without_stopping_the_script() {
    let run = run("mode=sent", Disconnect::AfterFirstFlush);

    assert_eq!(run.record("finish").unwrap()["finished"], false);
    assert!(run.reached("end"), "{:?}", run.records);
}

#[test]
fn a_close_after_a_successful_finish_discards_late_output() {
    let run = run("mode=late", Disconnect::AfterFinish);

    assert_eq!(run.record("finish").unwrap()["finished"], true);
    assert_eq!(run.record("late").unwrap()["closed"], true);
    assert!(run.reached("end"), "{:?}", run.records);
    assert!(run.never_aborted(), "{:?}", run.records);
    assert_eq!(run.writes_after_finish(), 0);
    assert!(run.control.is_client_closed());
}

#[test]
fn a_close_while_the_sink_ends_the_response_leaves_the_script_running() {
    let run = run("mode=late", Disconnect::DuringFinish);

    assert_eq!(run.record("finish").unwrap()["finished"], true);
    assert!(run.reached("end"), "{:?}", run.records);
    assert!(run.never_aborted(), "{:?}", run.records);
    assert!(
        !run.events
            .iter()
            .any(|event| matches!(event, Event::Abort(_)))
    );
    assert!(run.control.is_client_closed());
}

#[test]
fn a_failed_sink_write_leaves_a_web_script_running() {
    let run = run("mode=loop", Disconnect::FailsSecondWrite);

    assert_eq!(run.iterations(), [1, 2, 3, 4, 5]);
    assert!(run.reached("end"));
    assert!(run.never_aborted(), "{:?}", run.records);
    assert_eq!(run.report.abort_reason, Some(AbortReason::SinkFailure));
    assert!(
        run.events
            .contains(&Event::Abort(AbortReason::SinkFailure))
    );
}

#[test]
fn a_buffered_loop_that_never_flushes_reaches_its_end() {
    let run = run("mode=buffered", Disconnect::AfterFirstFlush);

    assert_eq!(run.iterations(), [1, 2, 3, 4, 5]);
    assert!(run.reached("end"), "{:?}", run.records);
}

#[test]
fn a_close_after_a_sink_failure_leaves_a_web_script_running() {
    let run = run("mode=loop", Disconnect::FailsSecondWriteThenCloses);

    assert_eq!(run.iterations(), [1, 2, 3, 4, 5]);
    assert!(run.reached("end"));
    assert!(run.never_aborted(), "{:?}", run.records);
    assert_eq!(run.report.abort_reason, Some(AbortReason::SinkFailure));
}

/// A POST over `post_max_size` makes request startup display a warning; the
/// sink refuses its headers as closed.
#[test]
fn a_client_gone_during_request_startup_leaves_the_engine_serving() {
    Engine::start().unwrap();
    let directory = TempDir::with_prefix("ripht-client-disconnect-").unwrap();
    let record = directory
        .path()
        .join("record.jsonl");
    let control = Arc::new(ExecutionControl::default());

    let report = Engine::execute_with_sink_and_options(
        WebRequest::post()
            .uri("/client_disconnect.php?mode=loop")
            .content_type("application/x-www-form-urlencoded")
            .body(vec![b'a'; 9 * 1024 * 1024])
            .env("RIPHT_DISCONNECT_RECORD", path_text(&record))
            .build(script())
            .unwrap(),
        DisconnectSink {
            events: Arc::new(Mutex::new(Vec::new())),
            control: Arc::clone(&control),
            disconnect: Disconnect::ClosedHeaders,
            writes: 0,
            flushes: 0,
            finished: false,
        },
        ExecutionOptions::default().control(control),
    )
    .expect("request startup completes");
    let records = std::fs::read_to_string(&record).unwrap();

    assert!(report.client_closed);
    assert!(
        records.contains(r#"{"phase":"shutdown","aborted":1}"#),
        "{records}"
    );
    assert!(!records.contains("iteration"), "{records}");
    assert!(
        run("mode=loop", Disconnect::FailsSecondWrite).reached("end"),
        "the next request runs"
    );
}
