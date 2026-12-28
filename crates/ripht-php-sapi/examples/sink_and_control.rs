//! Drives a request through a custom [`ResponseSink`] with an
//! [`ExecutionOptions`] deadline and inspects the resulting
//! [`ExecutionReport`].
//!
//! The sink sees status, headers, and body chunks as PHP produces them; the
//! report afterwards carries `php_success`, `timed_out`, `abort_reason`, and
//! `finalized_early`. Deadlines are cooperative: they cut off delivery at
//! output edges rather than preempting a computing script — pair them with a
//! process-level timeout (for example `ripht-host`'s request timeout) when
//! a hard stop is required.
//!
//! Run: `cargo run --example sink_and_control`

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ripht_php_sapi::{
    AbortReason, Engine, ExecutionOptions, ResponseHeader, ResponseSink,
    SinkResult, WebRequest,
};

/// Prints everything PHP sends and remembers whether the response finished.
#[derive(Default)]
struct PrintingSink {
    finished: bool,
}

impl ResponseSink for PrintingSink {
    fn send_headers(
        &mut self,
        status: u16,
        headers: &[ResponseHeader],
    ) -> SinkResult {
        println!("status: {status}");
        for header in headers {
            println!("header: {}: {}", header.name(), header.value());
        }
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        println!("body chunk ({} bytes)", bytes.len());
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        println!("response finished");
        SinkResult::Continue
    }

    fn abort(&mut self, reason: AbortReason) {
        println!("response aborted: {reason:?}");
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A generous deadline: this request completes well inside it, and the
    // report shows a clean run.
    let ctx = WebRequest::get().build(script("sink_events.php"))?;
    let report = Engine::execute_with_sink_and_options(
        ctx,
        PrintingSink::default(),
        ExecutionOptions::default()
            .deadline(Instant::now() + Duration::from_secs(30)),
    )?;

    println!(
        "report: php_success={} timed_out={} aborted={} abort_reason={:?} finalized_early={}",
        report.php_success,
        report.timed_out,
        report.aborted,
        report.abort_reason,
        report.finalized_early,
    );

    if !report.php_success || report.aborted {
        return Err("the request did not complete".into());
    }

    Ok(())
}
