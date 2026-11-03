//! The process title behind `cli_set_process_title()`.

use std::sync::OnceLock;

use super::ffi;

/// Hands PHP this process's argument and environment area for
/// `cli_set_process_title()`, as php-cli does when it starts. Returns whether
/// the platform lets the title be set.
///
/// The argument strings and the environment are copied first; the area they
/// occupied becomes the title buffer, and `environ` points at the copy. Only
/// the first call captures; later calls report the first one's result.
/// Captures on macOS, Linux with glibc and Windows; elsewhere this returns
/// `false`, and the title functions warn when called.
///
/// The change is process-wide and one-way.
///
/// # Safety
///
/// No other thread may read or write the environment while this runs, since
/// it replaces `environ`. On Linux the standard library reads the original
/// argument area, which becomes the title buffer: [`std::env::args`] returns
/// the title and empty strings afterwards, and must not run on any thread
/// while PHP may call `cli_set_process_title()`.
pub unsafe fn capture_process_title() -> bool {
    // The C side's capture happens once per process; this mirrors its result.
    static CAPTURED: OnceLock<bool> = OnceLock::new();

    // SAFETY: the caller guarantees no other thread reads the environment;
    // the once-cell keeps a second caller from racing the capture's statics.
    *CAPTURED.get_or_init(|| unsafe { ffi::ripht_sapi_capture_process_title() })
}
