//! The PHP-runtime floor: the 25 `ripht_*` natives a PHP runtime library runs on.
//!
//! [`RuntimeFloorExtension`] registers them through the ordinary extension
//! registry, as [`Capability::PhpNative`] functions, so a binary opts in by adding
//! it to its [`ExtensionSet`](crate::extension::ExtensionSet) and a host's worker
//! fingerprint covers it like any other native extension.
//!
//! ```text
//! natives    the 25 registered functions and their arginfo
//! reactor    process-global fd reactor behind opaque integer handles
//! protocol   the versioned values the natives answer with
//! mac        operation fingerprint over an installed secret
//! duplex     opens a registered duplex endpoint for PHP
//! memory     process resident set size and its peak
//! offload    runs a registered offload job on the floor's thread pool
//! fork       ripht_process_run's spawn and the child's boot
//! signals    SIGINT/SIGTERM handler, watcher, forced exit, "signals" endpoint
//! process    EngineProcess: the entry that wires all of the above
//! sys        the platform seam every socket and descriptor call goes through
//! ```
//!
//! Every native answers with a value. A failure is a refusal value such as
//! `unknown_handle`, `wrong_thread`, `secret_unavailable`, `unknown_endpoint`,
//! `unknown_job`, or `fork_entry_unwired`; nothing throws across the boundary and
//! no panic unwinds into PHP.
//!
//! `fork`, `signals`, and `duplex` exist on Unix only, where the process-event
//! layer they build on exists. Elsewhere the same 25 natives register:
//! `ripht_process_run` and the six `ripht_reactor_*` natives refuse
//! `unsupported_platform`, and `ripht_duplex_open` refuses `unknown_endpoint`.

#[cfg(unix)]
mod duplex;
#[cfg(unix)]
mod fork;
mod mac;
mod memory;
mod natives;
mod offload;
mod process;
mod protocol;
mod reactor;
#[cfg(unix)]
mod signals;
mod sys;

pub use mac::{FingerprintSecret, SecretError};
#[cfg(unix)]
pub use process::ForkBoot;
pub use process::{EngineProcess, EngineProcessError};
#[cfg(unix)]
pub use signals::{SignalEndpoint, SignalWatch, exit_by_signal, signal_subscriber};

use std::sync::OnceLock;

use super::descriptor::{Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion};
use super::error::ExtensionError;
use super::set::{EngineExtension, ExtensionRegistry, RegisteredExtensions};

/// The extension set whose duplex endpoints and offload jobs this process serves,
/// set once.
static INSTALLED: OnceLock<&'static RegisteredExtensions> = OnceLock::new();

/// A second [`install`] in one process.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AlreadyInstalled;

/// Freezes `registered` as the duplex endpoint and offload job tables this process
/// serves. The engine entry calls it once, before any PHP runs; the first install
/// wins.
///
/// # Errors
///
/// Returns [`AlreadyInstalled`] when a set is already installed; the installed set
/// is unchanged.
pub(crate) fn install(registered: &'static RegisteredExtensions) -> Result<(), AlreadyInstalled> {
    INSTALLED.set(registered).map_err(|_| AlreadyInstalled)
}

/// The installed extension set, or `None` before [`install`].
fn installed() -> Option<&'static RegisteredExtensions> {
    INSTALLED.get().copied()
}

/// Registers the PHP-runtime floor's native functions.
///
/// Add it to an [`ExtensionSet`](crate::extension::ExtensionSet) in the process
/// that runs PHP. Nothing registers it implicitly. It declares
/// [`Capability::PhpNative`] and is named `ripht-runtime-floor`, version `1.0.0`.
///
/// ```text
/// ripht_fd_*            opaque-handle fd reactor: open, socketpair, arm,
///                       disarm, poll, read, write, close
/// ripht_offload_thread  CPU work on a Rust thread, completion on a handle
/// ripht_std_stream      stdin, stdout, or stderr as a non-blocking handle
/// ripht_reactor_*       process-event waits: wait, watch, unwatch, notify,
///                       consume_work, close
/// ripht_net_connect*    non-blocking outbound TCP connect
/// ripht_process_run     Rust-owned fork of a PHP child
/// ripht_duplex_open     a registered duplex endpoint as a handle
/// ripht_fingerprint_*   mint and verify an operation fingerprint
/// ripht_process_memory  process resident set size and its peak
/// ripht_offload_call    a registered offload job, its reply on a handle
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct RuntimeFloorExtension;

impl EngineExtension for RuntimeFloorExtension {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-runtime-floor").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.php()?.functions(&natives::FUNCTIONS)
    }
}

/// Spawns the child behind `ripht_process_run`, returning its parent-end handle and
/// pid, or a refusal reason: `fork_entry_unwired` until [`EngineProcess::enter`] ran
/// and `fork_boot_unavailable` until [`EngineProcess::fork_boot`] was set.
#[cfg(unix)]
pub(crate) fn process_run() -> Result<(u64, i64), String> {
    fork::spawn_child()
}

/// Refuses `ripht_process_run` with `unsupported_platform`: this platform has no
/// fork child.
#[cfg(windows)]
pub(crate) fn process_run() -> Result<(u64, i64), String> {
    Err(protocol::UNSUPPORTED_PLATFORM.to_string())
}

/// Opens the registered duplex endpoint `endpoint` behind `ripht_duplex_open`,
/// returning its handle or a refusal reason.
#[cfg(unix)]
pub(crate) fn duplex_open(endpoint: &str) -> Result<u64, String> {
    duplex::open(endpoint)
}

/// Refuses `ripht_duplex_open` with `unknown_endpoint`, which PHP reads as an
/// endpoint that is not registered: this platform has no duplex endpoints.
#[cfg(windows)]
pub(crate) fn duplex_open(_endpoint: &str) -> Result<u64, String> {
    Err(protocol::UNKNOWN_ENDPOINT.to_string())
}

/// Ends the request-scoped floor state: wakes any thread parked in the reactor's
/// poll, closes every reactor handle, and restores the standard descriptors'
/// original flags. Idempotent. Runs at shutdown, before a fork child exits, and
/// after every request a serve worker runs.
pub(crate) fn reset() {
    reactor::reset();
}

/// Waits up to `bound` for the stdout relay to deliver every byte PHP's stdout
/// handles accepted, so a write to stdout made next lands after them. Gives up
/// silently when the bound passes, as when the reader of stdout stalls.
#[cfg(windows)]
pub(crate) fn stdout_barrier(bound: std::time::Duration) {
    let _ = sys::std_barrier(1, bound);
}

/// The serve worker's after-request hook: [`reset`], so no handle a request
/// opened — including one a PHP fatal abandoned — can be named by the next.
#[cfg(feature = "serve")]
pub(crate) fn request_reset() {
    reset();
}

/// Serializes the unit tests that touch the floor's process-global state.
#[cfg(test)]
pub(crate) fn test_globals() -> std::sync::MutexGuard<'static, ()> {
    static GLOBALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    GLOBALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::process_run;
    use super::{RuntimeFloorExtension, reset, test_globals};
    use crate::extension::{EngineExtension, ExtensionSet};

    #[cfg(unix)]
    #[test]
    fn process_run_refuses_until_the_entry_is_wired() {
        assert_eq!(process_run(), Err("fork_entry_unwired".to_string()));
    }

    #[test]
    fn the_floor_registers_as_a_php_native_extension() {
        let descriptor = RuntimeFloorExtension.descriptor();

        assert_eq!(descriptor.name().as_str(), "ripht-runtime-floor");
        assert!(
            ExtensionSet::default()
                .extension(RuntimeFloorExtension)
                .build()
                .is_ok()
        );
    }

    #[test]
    fn reset_before_anything_opened_is_a_no_op() {
        let _globals = test_globals();

        reset();
        reset();
    }
}
