//! A panic in a request state's `Drop` cannot wedge the engine.
//!
//! Request state is released inside request teardown. On the normal path the
//! panic reaches the caller of the execute method; on an early-error path the
//! guard's `Drop` contains it so the error being returned survives. Either way
//! the engine must be back between requests, which the final request proves.
//!
//! Own binary, because a state destructor that panics is one mistake from
//! taking the process down.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::{
    AbortReason, ExecutionError, ExecutionOptions, ResponseHeader,
    ResponseSink, RiphtSapi, SinkResult, WebRequest,
};

static STATE_DROPS: AtomicUsize = AtomicUsize::new(0);

/// State whose destructor misbehaves, like host code with a broken `Drop`.
struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        STATE_DROPS.fetch_add(1, Ordering::SeqCst);

        panic!("request state destructor panicked");
    }
}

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

fn request() -> WebRequest {
    WebRequest::get()
}

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php")
}

fn options() -> ExecutionOptions {
    ExecutionOptions::default().with_request_state(Arc::new(PanicOnDrop))
}

#[test]
fn a_panicking_state_destructor_leaves_the_engine_usable() {
    STATE_DROPS.store(0, Ordering::SeqCst);

    let php = RiphtSapi::instance();

    let normal = catch_unwind(AssertUnwindSafe(|| {
        php.execute_with_sink_and_options(
            request()
                .build(script())
                .expect("valid request"),
            DiscardSink,
            options(),
        )
    }));

    assert!(
        normal.is_err(),
        "on the normal path the panic reaches the caller"
    );
    assert_eq!(STATE_DROPS.load(Ordering::SeqCst), 1);

    let early = catch_unwind(AssertUnwindSafe(|| {
        php.execute_with_sink_and_options(
            request()
                .build(script())
                .expect("valid request")
                .ini("this.ini.key.does.not.exist", "1"),
            DiscardSink,
            options(),
        )
    }));

    assert!(
        matches!(early, Ok(Err(ExecutionError::IniOverrideFailed { .. }))),
        "the guard contains the panic so the INI error survives: {early:?}"
    );
    assert_eq!(STATE_DROPS.load(Ordering::SeqCst), 2);

    let after = php.execute(
        request()
            .build(script())
            .expect("valid request"),
    );

    assert!(
        after.is_ok(),
        "the engine must be back between requests: {after:?}"
    );
}
