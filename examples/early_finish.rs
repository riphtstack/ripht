//! Observes `fastcgi_finish_request()` from the host side.
//!
//! The PHP script sends its response, finalizes it early, then keeps
//! working. The sink sees the finish while the script is still running, and
//! [`ExecutionReport::post_finish_duration`] records how long the script
//! continued after the response was already complete — the pattern used for
//! post-response work like queue dispatch or logging.
//!
//! Run: `cargo run --example early_finish`

use std::path::PathBuf;

use ripht_php_sapi::{
    AbortReason, ResponseHeader, ResponseSink, RiphtSapi, SinkResult,
    WebRequest,
};

/// Collects the body and reports when the response finished.
#[derive(Default)]
struct EarlySink {
    body: Vec<u8>,
    finished: bool,
}

impl ResponseSink for EarlySink {
    fn send_headers(
        &mut self,
        status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        println!("status: {status}");
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.body
            .extend_from_slice(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        println!(
            "response finished early with {} body bytes; script still running",
            self.body.len()
        );
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        self.finished
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sapi = RiphtSapi::instance();

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/early_finish_demo.php");

    let report = sapi.execute_with_sink(
        WebRequest::get().build(script)?,
        EarlySink::default(),
    )?;

    println!(
        "report: finalized_early={} post_finish_duration={:?}",
        report.finalized_early, report.post_finish_duration,
    );

    assert!(
        report.finalized_early,
        "script called fastcgi_finish_request"
    );
    assert!(
        report
            .post_finish_duration
            .is_some_and(|duration| duration.as_millis() >= 100),
        "post-finish continuation should be observed"
    );

    println!("early finish ok");

    Ok(())
}
