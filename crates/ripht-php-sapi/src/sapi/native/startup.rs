//! A host hook that runs once inside Ripht's module MINIT.
//!
//! Some engine hooks can only be installed while modules start, or are
//! simplest to install there: `zend_compile_file`, `zend_execute_ex`,
//! observer registrations, `zend_error_cb`. A host installs them from Rust
//! through this hook instead of carrying its own C shim and module.

use std::os::raw::c_char;
use std::sync::OnceLock;

use super::{Call, ffi};
use crate::SapiError;

/// The hook MINIT runs; mirrors PHP's one module startup per process, whose C entry
/// takes no context.
static STARTUP_HOOK: OnceLock<extern "C" fn()> = OnceLock::new();

/// Runs `hook` once while the engine starts, inside Ripht's module MINIT and
/// after the classes from [`configure_classes`](super::configure_classes) are
/// registered.
///
/// The hook runs on the starting thread with module startup in progress: the
/// compiler globals and the function and class tables are live, no request
/// exists, and nothing has executed PHP yet. It is the place to swap an engine
/// function pointer such as `zend_compile_file`, keeping the previous value to
/// call through. To rewrite or reject PHP source, register a
/// [`CompileTransform`](crate::CompileTransform) instead.
///
/// Two engine facts bound what a hook installed here can do:
///
/// - **Opcache wraps `zend_compile_file` after this hook**, in
///   `accel_post_startup`, and calls the wrapper it found only on a cache miss.
///   A host wrapper therefore sees each file when it is compiled, not each
///   time it is included; a source transform still applies, because the cached
///   script is the transformed one.
/// - **Overriding `zend_execute_ex` disables the JIT**: opcache turns the JIT
///   off when it finds `zend_execute_ex` replaced.
///
/// [`class_declared`] checks a class from inside the hook. Calling
/// [`configure_classes`](super::configure_classes) or `configure_startup`
/// from it fails with [`SapiError::AlreadyInitialized`]. The hook does not run
/// when startup is already failing because a configured class collided with
/// an existing one. A panic in the hook aborts the process, as any panic
/// leaving an `extern "C"` function does; PHP cannot unwind it.
///
/// # Errors
///
/// - [`SapiError::AlreadyInitialized`] once engine startup has begun,
///   including from inside the hook itself.
/// - [`SapiError::AlreadyConfigured`] on a second call.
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

/// Whether PHP has a class named `name` (ASCII case-insensitive; a leading `\`
/// is accepted), read from the compiler's class table.
///
/// From a startup hook this sees the core classes, every statically built
/// extension's, and the host's own from
/// [`configure_classes`](super::configure_classes). Inside a request it also
/// sees the classes PHP code has declared so far.
///
/// Inside a native callback, use the safe [`Call::class_declared`] instead.
///
/// # Safety
///
/// Call only from a [`configure_startup`] hook or from inside a native
/// callback (while an [`invoke`](super::invoke) or
/// [`invoke_throwing`](super::invoke_throwing) closure runs). Anywhere else the
/// class table may be unallocated, or being changed by PHP on another thread.
pub unsafe fn class_declared(name: &str) -> bool {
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
    /// Whether PHP has a class named `name` (ASCII case-insensitive; a leading
    /// `\` is accepted): the core's, every extension's, the host's from
    /// [`configure_classes`](super::configure_classes), and those PHP code has
    /// declared so far in this request.
    pub fn class_declared(&self, name: &str) -> bool {
        // SAFETY: a `Call` exists only inside a native callback, which holds
        // the engine entry, so the class table is live and not being mutated.
        unsafe { class_declared(name) }
    }
}
