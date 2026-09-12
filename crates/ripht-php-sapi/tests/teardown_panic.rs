//! A panic in request teardown must not replace the error being returned.
//!
//! `RequestGuard::drop` runs on every early-error path, and the work it does
//! there is not panic-free: dropping the server context drops a host-supplied
//! `Box<dyn ResponseSink>` whose `Drop` is arbitrary host code. Unguarded, that
//! panic escapes the guard and replaces the `Err` the caller was about to
//! receive — the failure gets reported as a panic about a destructor rather
//! than as the INI error that actually happened.
//!
//! The worse case — the same panic arriving *during* an unwind, where a double
//! panic aborts — is not constructible through today's API: `finish()` forgets
//! the guard on success, PHP-driven sink calls are contained at the C boundary,
//! and no `execute_*` method accepts both custom hooks and a custom sink. The
//! guard covers it anyway; this test pins the half that is reachable.
//!
//! Own binary, because the unguarded form is one bad `Drop` away from aborting.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "tracing")]
use tracing::{Event, Level, Subscriber};
#[cfg(feature = "tracing")]
use tracing_subscriber::{layer::Context, prelude::*, registry::LookupSpan};

use ripht_php_sapi::{
    AbortReason, CliRequest, ExecutionError, ResponseHeader, ResponseSink,
    RiphtSapi, SinkResult,
};

static PAYLOAD_DROPS: AtomicUsize = AtomicUsize::new(0);
static SINK_DROPS: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "tracing")]
static TRACE_EVENTS: AtomicUsize = AtomicUsize::new(0);

struct RecursivePanicPayload;

impl Drop for RecursivePanicPayload {
    fn drop(&mut self) {
        PAYLOAD_DROPS.fetch_add(1, Ordering::Relaxed);
        std::panic::panic_any(RecursivePanicPayload);
    }
}

/// A sink that panics when dropped, like host code with a broken destructor.
struct PanicOnDrop;

impl ResponseSink for PanicOnDrop {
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

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        SINK_DROPS.fetch_add(1, Ordering::Relaxed);
        std::panic::panic_any(RecursivePanicPayload);
    }
}

#[cfg(feature = "tracing")]
struct PanicOnEvent;

#[cfg(feature = "tracing")]
impl<S> tracing_subscriber::Layer<S> for PanicOnEvent
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if *event.metadata().level() != Level::ERROR
            || event.metadata().module_path()
                != Some("ripht_php_sapi::sapi::executor")
        {
            return;
        }

        TRACE_EVENTS.fetch_add(1, Ordering::Relaxed);
        panic!("tracing subscriber rejected the teardown diagnostic");
    }
}

fn php_script_path(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// The caller learns why execution failed, not that a destructor misbehaved.
///
/// An unapplicable INI override fails after the guard is armed, so returning
/// the error drops the guard, which drops the sink, which panics. The
/// assertion is that the returned error still describes the INI failure.
#[test]
fn a_panicking_sink_destructor_does_not_replace_the_execution_error() {
    PAYLOAD_DROPS.store(0, Ordering::Relaxed);
    SINK_DROPS.store(0, Ordering::Relaxed);
    #[cfg(feature = "tracing")]
    TRACE_EVENTS.store(0, Ordering::Relaxed);

    #[cfg(feature = "tracing")]
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(PanicOnEvent),
    );

    let php = RiphtSapi::instance();
    let context = CliRequest::new()
        .build(php_script_path("hello.php"))
        .expect("build CLI request")
        .ini("this.ini.key.does.not.exist", "1");

    let outcome = php.execute_with_sink(context, PanicOnDrop);

    assert!(
        matches!(outcome, Err(ExecutionError::IniOverrideFailed { .. })),
        "the INI failure must survive the panicking destructor: {outcome:?}"
    );
    assert_eq!(SINK_DROPS.load(Ordering::Relaxed), 1);
    assert_eq!(PAYLOAD_DROPS.load(Ordering::Relaxed), 0);
    #[cfg(feature = "tracing")]
    assert_eq!(TRACE_EVENTS.load(Ordering::Relaxed), 1);

    // Reaching here at all proves the panic did not escape. The engine must
    // also still be usable, which is the guard's actual promise.
    let second = php.execute(
        CliRequest::new()
            .build(php_script_path("hello.php"))
            .expect("build CLI request"),
    );

    assert!(
        second.is_ok(),
        "the engine must be back between requests: {second:?}"
    );
}
