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

use ripht_php_sapi::{
    AbortReason, CliRequest, ExecutionError, ResponseHeader, ResponseSink,
    RiphtSapi, SinkResult,
};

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
        panic!("host sink destructor panicked");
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
