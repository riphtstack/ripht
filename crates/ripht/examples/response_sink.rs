//! Combine stable response values with advanced transport sink controls.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example response_sink --locked --offline`

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ripht::{
    Engine,
    advanced::execution::{ExecutionOptions, ResponseSink, SinkResult},
    execution::{AbortReason, ResponseHeader, WebRequest},
};

#[derive(Default)]
struct ResponseState {
    status: Option<u16>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    flushes: usize,
    finished: bool,
    aborted: Option<AbortReason>,
}

struct TransportSink {
    state: Rc<RefCell<ResponseState>>,
}

impl ResponseSink for TransportSink {
    fn send_headers(&mut self, status: u16, headers: &[ResponseHeader]) -> SinkResult {
        let mut state = self.state.borrow_mut();
        state.status = Some(status);
        state.headers = headers
            .iter()
            .map(|header| (header.name().to_owned(), header.value().to_owned()))
            .collect();
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.state.borrow_mut().body.extend_from_slice(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        self.state.borrow_mut().flushes += 1;
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.state.borrow_mut().finished = true;
        SinkResult::Continue
    }

    fn abort(&mut self, reason: AbortReason) {
        self.state.borrow_mut().aborted = Some(reason);
    }

    fn is_finished(&self) -> bool {
        self.state.borrow().finished
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::try_instance()?;
    let request = WebRequest::get().build(example_script("stream.php"))?;
    let state = Rc::new(RefCell::new(ResponseState::default()));
    let sink = TransportSink {
        state: Rc::clone(&state),
    };
    let options = ExecutionOptions::with_deadline(Instant::now() + Duration::from_secs(30));
    let report = engine.execute_with_sink_and_options(request, sink, options)?;
    let state = state.borrow();

    println!("status: {}", state.status.unwrap_or_default());
    println!("headers: {}", state.headers.len());
    println!("flushes: {}", state.flushes);
    println!("body: {}", String::from_utf8_lossy(&state.body));
    println!(
        "report: php_success={} timed_out={} aborted={}",
        report.php_success, report.timed_out, report.aborted
    );

    let content_type_seen = state.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("Content-Type") && value.starts_with("text/plain")
    });
    if !report.php_success
        || state.status != Some(200)
        || !content_type_seen
        || state.flushes != 1
        || state.body != b"first chunk\nsecond chunk\n"
        || !state.finished
        || state.aborted.is_some()
    {
        return Err("response did not finish cleanly".into());
    }

    Ok(())
}

fn example_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/php")
        .join(name)
}
