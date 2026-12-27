//! Process-title initialization for PHP's `cli_set_process_title()`.

use std::sync::OnceLock;

use super::ffi;

/// Captures the process's `argv` and environment block so PHP's
/// `cli_set_process_title()` and `cli_get_process_title()` can update the OS
/// process title (when [`SapiConfig::cli_functions`](crate::SapiConfig::cli_functions)
/// is enabled).
///
/// Copies the original argument strings and environment, repoints `environ` at
/// the copy, and turns the original block into the process-title buffer. Runs
/// once per process; later calls return the cached result. Supported on macOS,
/// glibc Linux, and Windows; returns `false` on other platforms.
///
/// # Safety
///
/// No other thread may read or modify environment variables while this runs
/// because it replaces `environ`. On Linux, [`std::env::args`] reads from the
/// original `argv` buffer that becomes the title area, so do not call
/// [`std::env::args`] on any thread while PHP may call
/// `cli_set_process_title()`.
pub unsafe fn capture_process_title() -> bool {
    // The C side's capture happens once per process; this mirrors its result.
    static CAPTURED: OnceLock<bool> = OnceLock::new();

    // SAFETY: the caller guarantees no other thread reads the environment;
    // the once-cell keeps a second caller from racing the capture's statics.
    *CAPTURED.get_or_init(|| unsafe { ffi::ripht_sapi_capture_process_title() })
}
