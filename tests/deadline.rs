//! Proves the documented cooperative-deadline semantics against a CPU-bound
//! script that emits no output while computing.
//!
//! The deadline is observed at output edges (`ub_write`, flush, header
//! send), not preemptively: a script that computes silently runs to
//! completion, and the deadline shows up as a timed-out, aborted report with
//! post-deadline output suppressed. Preemptive interruption is a
//! host/process-supervision concern (for example `ripht-server`'s
//! request-level timeout), not an embed-level guarantee.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ripht_php_sapi::{
    AbortReason, ExecutionOptions, ResponseHeader, ResponseSink, RiphtSapi,
    SinkResult, WebRequest,
};

#[derive(Clone, Default)]
struct CollectingSink {
    body: Arc<Mutex<Vec<u8>>>,
    aborted: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl ResponseSink for CollectingSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.body
            .lock()
            .expect("body lock")
            .extend_from_slice(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished
            .store(true, Ordering::SeqCst);
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {
        self.aborted
            .store(true, Ordering::SeqCst);
    }

    fn is_finished(&self) -> bool {
        self.finished
            .load(Ordering::SeqCst)
    }
}

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

#[test]
fn deadline_is_cooperative_not_preemptive() {
    let sapi = RiphtSapi::instance();
    let sink = CollectingSink::default();
    let body = Arc::clone(&sink.body);
    let aborted = Arc::clone(&sink.aborted);

    let ctx = WebRequest::get()
        .build(script("busy_no_output.php"))
        .expect("request");

    let started = Instant::now();
    let report = sapi
        .execute_with_sink_and_options(
            ctx,
            sink,
            ExecutionOptions::with_deadline(
                Instant::now() + Duration::from_millis(100),
            ),
        )
        .expect("execution proceeds despite the expired deadline");
    let elapsed = started.elapsed();

    // The busy loop ran to completion: nothing preempted the engine.
    assert!(
        elapsed >= Duration::from_secs(2),
        "script should not be interrupted mid-computation, ran {elapsed:?}"
    );

    // The deadline was observed at the first output edge afterwards.
    assert!(report.timed_out, "report must record the missed deadline");
    assert_eq!(report.abort_reason, Some(AbortReason::DeadlineExceeded));
    assert!(
        aborted.load(Ordering::SeqCst),
        "sink must observe the abort"
    );
    let delivered = body
        .lock()
        .expect("body lock")
        .clone();
    assert!(
        delivered.is_empty(),
        "post-deadline output must be suppressed, got {:?}",
        String::from_utf8_lossy(&delivered)
    );
}
