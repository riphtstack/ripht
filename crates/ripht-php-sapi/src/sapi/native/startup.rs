//! Registering a one-time startup hook that runs inside PHP module startup
//! (MINIT) before any PHP request executes.
//!
//! Use [`configure_startup`] to install low-level Zend hooks that must be set
//! during module startup (such as `zend_compile_file`, `zend_execute_ex`,
//! observer callbacks, or `zend_error_cb`) directly from Rust.

use std::os::raw::c_char;
use std::sync::OnceLock;

use super::{Call, ffi};
use crate::SapiError;

/// The hook MINIT runs; mirrors PHP's one module startup per process, whose C entry
/// takes no context.
static STARTUP_HOOK: OnceLock<extern "C" fn()> = OnceLock::new();

/// Registers a callback to run once during PHP module startup (MINIT), right
/// after [`Registrations::classes`](super::Registrations::classes) classes are
/// registered and before any PHP code runs.
///
/// When `hook` runs on the startup thread, PHP's compiler globals and function
/// and class tables are live, and no request has started yet. Keep two Zend
/// engine details in mind when hooking compiler or executor pointers here:
///
/// - **OPcache wraps `zend_compile_file` after MINIT** (in
///   `accel_post_startup`) and calls your wrapper only on cache misses; a
///   source transform still takes effect because OPcache caches the
///   transformed script.
/// - **Replacing `zend_execute_ex` disables OPcache JIT** for the process.
///
/// To rewrite or reject PHP source, use a
/// [`CompileTransform`](crate::CompileTransform) instead.
///
/// Inside `hook`, use [`is_class_declared`] to inspect declared PHP classes. Do
/// not unwind out of `hook` (a panic crossing `extern "C"` aborts the process),
/// and do not call [`Registrations::configure`](super::Registrations::configure) or
/// `configure_startup` from inside it.
///
/// # Errors
///
/// - [`SapiError::AlreadyInitialized`] once engine startup has begun.
/// - [`SapiError::AlreadyConfigured`] if a startup hook was already registered.
pub fn configure_startup(hook: extern "C" fn()) -> Result<(), SapiError> {
    if crate::sapi::engine_init_attempted() {
        return Err(SapiError::AlreadyInitialized);
    }

    STARTUP_HOOK
        .set(hook)
        .map_err(|_| SapiError::AlreadyConfigured)
}

/// Read by `csrc/ripht_module.c` during MINIT.
#[unsafe(no_mangle)]
extern "C" fn ripht_startup_hook() -> Option<extern "C" fn()> {
    STARTUP_HOOK.get().copied()
}

/// Returns `true` if PHP's class table currently contains a class named `name`
/// (ASCII case-insensitive; a leading `\` is optional).
///
/// Inside a [`configure_startup`] hook, this sees core PHP classes, statically
/// linked extensions' classes, and native classes registered with
/// [`Registrations::classes`](super::Registrations::classes). Inside a native callback,
/// prefer the safe [`Call::is_class_declared`] method instead.
///
/// # Safety
///
/// Must be called only from a [`configure_startup`] hook or while holding an
/// active native callback frame ([`invoke`](super::invoke) or
/// [`invoke_throwing`](super::invoke_throwing)). Calling elsewhere can read an
/// uninitialized or concurrently mutated class table.
pub unsafe fn is_class_declared(name: &str) -> bool {
    let name = name
        .strip_prefix('\\')
        .unwrap_or(name);

    // SAFETY: the caller guarantees the class table is live and not being
    // mutated; the pointer and length come from a live `&str`.
    unsafe {
        ffi::ripht_class_declared(name.as_ptr().cast::<c_char>(), name.len())
            != 0
    }
}

impl Call<'_> {
    /// Returns `true` if a PHP class named `name` is currently declared (ASCII
    /// case-insensitive; a leading `\` is optional), including core,
    /// extension, native, and script-declared classes.
    pub fn is_class_declared(&self, name: &str) -> bool {
        // SAFETY: a `Call` exists only inside a native callback, which holds
        // the engine entry, so the class table is live and not being mutated.
        unsafe { is_class_declared(name) }
    }
}
