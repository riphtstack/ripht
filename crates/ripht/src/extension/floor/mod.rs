//! Low-level native PHP runtime floor (`ripht_*` functions) for non-blocking
//! I/O, worker-local offload jobs, duplex byte channels, PHP children,
//! HMAC message fingerprinting, process memory inspection, and Unix signals.
//!
//! [`RuntimeFloorExtension`] registers all 27 `ripht_*` functions through the
//! standard extension registry as [`Capability::PhpNative`], so any app or
//! worker opts in by adding it to its
//! [`ExtensionSet`](crate::extension::ExtensionSet).
//!
//! ```text
//! natives    the 27 registered PHP functions and their Zend arginfo tables
//! reactor    non-blocking fd/socket readiness poller behind opaque integer handles
//! protocol   versioned PHP array value builders for events, ok replies, and refusals
//! mac        HMAC-SHA256 message fingerprinting over a process-local secret
//! duplex     opens registered duplex endpoints for PHP
//! endpoint   DuplexSocket and its std/Tokio stream conversions
//! memory     process RSS and peak RSS from the OS (plus optional Rust allocator stats)
//! offload    worker-local thread pool for registered offload jobs
//! children   ripht_process_run child spawn, preamble transfer, and child boot, the
//!            running children (kill, reap, timeouts, hard exit) and the ready ones
//! signals    Unix SIGINT/SIGTERM watcher, forced exit, and "signals" duplex endpoint
//! process    EngineProcess: process-wide startup, child dispatch, and shutdown handle
//! sys        OS-specific socket, standard-stream, and thread-mask wrappers
//! ```
//!
//! Every `ripht_*` function returns an associative array value: `['ok' => true, ...]`
//! on success, or `['protocol' => 1, 'kind' => 'refused', 'reason' => ...]`. A wrong
//! argument throws the `TypeError`, `ArgumentCountError` or `ValueError` PHP's own
//! functions throw.
//!
//! On Windows, the same 27 functions register; the six Unix-only
//! `ripht_reactor_*` process-event functions return `unsupported_platform`.
//! Child spawning, killing, and reaping work on macOS, Linux, and Windows.

mod children;
#[cfg(all(feature = "serve", any(target_os = "linux", target_os = "macos")))]
pub(crate) use children::CHILD_EMBEDDED_CACHE_ENV;
#[cfg(feature = "serve")]
pub(crate) use children::CHILD_ENV;
#[cfg(feature = "serve")]
pub(crate) use children::is_php_child;
mod duplex;
mod endpoint;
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

pub use endpoint::{DuplexReadHalf, DuplexSocket, DuplexStdStream, DuplexStream, DuplexWriteHalf};
pub use mac::{FingerprintSecret, SecretError};
pub use process::{ChildBoot, EngineProcess, EngineProcessError, SignalShutdown, SignalStop};
#[cfg(unix)]
pub use ripht_host::process::capabilities::{CapabilityError, CapabilityScope};
#[cfg(unix)]
pub(crate) use signals::SignalSubscribers;
#[cfg(unix)]
pub use signals::{SignalEndpointExtension, SignalShutdownWatch, SignalWatch, exit_by_signal};

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::descriptor::{Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion};
use super::error::ExtensionError;
use super::set::{Extension, ExtensionRegistry, RegisteredExtensions};
use duplex::DuplexEndpoints;
use offload::OffloadPool;
use reactor::Reactor;

/// Whether `config`'s INI entries and identity strings fit what a PHP child
/// is handed.
#[cfg(feature = "serve")]
pub(crate) fn child_ini_fits(config: &ripht_php_sapi::SapiConfig) -> bool {
    children::InheritedIni::of(config).fits()
}

#[derive(Debug, Default)]
pub(crate) struct ProcessFacts {
    children: children::ChildProcessState,
    fingerprints: mac::FingerprintState,
    clock: protocol::ProtocolClock,
    #[cfg(unix)]
    capabilities: ripht_host::process::capabilities::CapabilityRuntime,
}

/// An absolute deadline for a relative grace. An unrepresentable grace is
/// reduced until it names the longest practical wait this clock can express.
fn deadline_after(grace: Duration) -> Instant {
    let now = Instant::now();
    let mut bounded = grace;

    loop {
        if let Some(deadline) = now.checked_add(bounded) {
            return deadline;
        }

        bounded /= 2;
    }
}

/// The floor's parts. [`RuntimeFloorExtension`] creates them as it registers, its
/// natives capture the parts they reach, and the registered set holds the floor
/// until [`EngineProcess::enter`] takes it.
pub(crate) struct Floor {
    reactor: Arc<Reactor>,
    offload: Arc<OffloadPool>,
    duplex: Arc<DuplexEndpoints>,
    facts: Arc<ProcessFacts>,
}

impl fmt::Debug for Floor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Floor").finish_non_exhaustive()
    }
}

impl Floor {
    fn new() -> Self {
        Self {
            reactor: Arc::new(Reactor::new()),
            offload: Arc::new(OffloadPool::new()),
            duplex: Arc::new(DuplexEndpoints::new()),
            facts: Arc::new(ProcessFacts::default()),
        }
    }

    fn reactor(&self) -> Arc<Reactor> {
        Arc::clone(&self.reactor)
    }

    fn offload(&self) -> Arc<OffloadPool> {
        Arc::clone(&self.offload)
    }

    fn duplex(&self) -> Arc<DuplexEndpoints> {
        Arc::clone(&self.duplex)
    }

    fn facts(&self) -> Arc<ProcessFacts> {
        Arc::clone(&self.facts)
    }

    /// Fills the endpoint and job tables from the set `registered`, once; a later
    /// fill changes nothing. Until then the floor's natives refuse every endpoint
    /// `unknown_endpoint` and every job `unknown_job`.
    pub(crate) fn install(&self, registered: &RegisteredExtensions) {
        self.duplex.fill(registered.duplex_registrations().table());
        self.offload
            .fill(registered.offload_registrations().table());
    }

    /// Ends the request-scoped floor state: wakes any thread parked in the
    /// reactor's poll, closes every reactor handle, and restores the standard
    /// descriptors' original flags. Idempotent. Runs at shutdown and before a PHP
    /// child exits.
    pub(crate) fn reset(&self) {
        #[cfg(feature = "serve")]
        children::shutdown(&self.facts.children);
        children::running::end_request();
        self.reactor.reset();
    }

    /// [`reset`](Self::reset), then waits up to `grace` for duplex handlers.
    pub(crate) fn shutdown(&self, grace: Duration) {
        self.shutdown_by(deadline_after(grace));
    }

    /// [`reset`](Self::reset), then waits until `deadline` for duplex handlers.
    pub(crate) fn shutdown_by(&self, deadline: Instant) {
        self.reset();
        self.duplex.join_handlers_until(deadline);
    }

    #[cfg(feature = "serve")]
    pub(crate) fn worker_ready(
        &self,
    ) -> impl FnOnce(ripht_php_worker::WorkerReporter) + Send + Sync + 'static {
        let facts = self.facts();
        move |reporter| children::prespawn(&facts, reporter)
    }

    /// The serve worker's after-request hook. It ends the request's PHP children and
    /// closes the handles the request opened, those a PHP fatal error abandoned
    /// included, so the next request cannot name them. Then it starts new ready
    /// children for the ones the request used.
    #[cfg(feature = "serve")]
    pub(crate) fn request_reset(&self) -> impl Fn() + Send + Sync + 'static {
        let reactor = self.reactor();
        let facts = self.facts();

        move || {
            children::running::end_request();
            reactor.end_request();
            children::refill(&facts);
        }
    }

    /// The parts the signal watcher's forced exit releases.
    #[cfg(unix)]
    pub(crate) fn release_parts(&self) -> (Arc<Reactor>, Arc<DuplexEndpoints>) {
        (self.reactor(), self.duplex())
    }
}

/// Extension that registers Ripht's 27 low-level `ripht_*` runtime floor
/// functions in PHP workers.
///
/// Required in your [`ExtensionSet`](crate::extension::ExtensionSet) whenever
/// you use [`Capability::Offload`], [`Capability::Duplex`], PHP children
/// (`App::children`), or PHP libraries built on Ripht's non-blocking I/O
/// primitives. Named `ripht-runtime-floor` (version `1.1.0`), declaring
/// [`Capability::PhpNative`].
///
/// # Registered function families
///
/// - `ripht_fd_*` — non-blocking handle reactor (`open`, `socketpair`, `arm`,
///   `disarm`, `poll`, `read`, `write`, `close`, `shutdown_write`)
/// - `ripht_std_stream` — non-blocking handle for stdin (`0`), stdout (`1`), or
///   stderr (`2`)
/// - `ripht_net_connect`, `ripht_net_connect_result` — non-blocking outbound TCP
/// - `ripht_offload_call` — registered Rust jobs on worker threads
/// - `ripht_duplex_open` — open a registered bidirectional byte channel
/// - `ripht_process_run`, `ripht_process_kill`, `ripht_process_reap`,
///   `ripht_process_hard_exit` — managed PHP child processes
/// - `ripht_reactor_*` — Unix process-event waits (`wait`, `watch`, `unwatch`,
///   `notify`, `consume_work`, `close`)
/// - `ripht_fingerprint_mint`, `ripht_fingerprint_verify` — HMAC-SHA256 message
///   tags
/// - `ripht_process_memory` — OS resident memory (RSS, peak RSS, and optional
///   Rust heap counters)
#[derive(Clone, Copy, Debug, Default)]
pub struct RuntimeFloorExtension;

impl Extension for RuntimeFloorExtension {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-runtime-floor").expect("the extension name is valid"),
            ExtensionVersion::new(1, 1, 0),
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let floor = Floor::new();

        natives::register(&mut registry.php()?, &floor)?;
        registry.hand_floor(floor);

        Ok(())
    }
}

/// Ends the live spawned child `pid` behind `ripht_process_kill`: `SIGKILL` on
/// Unix, `TerminateProcess` through its handle on Windows. A pid already reaped
/// here returns without a signal; any other pid is refused `unknown_process`.
pub(crate) fn process_kill(pid: i64) -> Result<(), String> {
    children::running::kill(pid).map(drop)
}

/// Waits for the spawned child `pid` and reaps it behind `ripht_process_reap`,
/// returning its exit status or signal, or neither when it was reaped before.
pub(crate) fn process_reap(pid: i64) -> Result<children::running::Exit, String> {
    children::running::reap(pid)
}

/// Waits up to `bound` for the stdout relay to deliver every byte PHP's stdout
/// handles accepted, so a write to stdout made next lands after them. Gives up
/// silently when the bound passes, as when the reader of stdout stalls.
#[cfg(windows)]
pub(crate) fn stdout_barrier(bound: std::time::Duration) {
    let _ = sys::std_barrier(1, bound);
}

/// Serializes the unit tests that touch the floor's process-wide state: the
/// standard descriptors' flags, the children table, and the test statics.
#[cfg(test)]
pub(crate) fn test_globals() -> std::sync::MutexGuard<'static, ()> {
    static GLOBALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    GLOBALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether `check` holds in a copy of this process, as `pcntl_fork` makes one.
#[cfg(all(test, unix))]
pub(crate) fn holds_in_a_forked_copy(check: impl FnOnce() -> bool) -> bool {
    // SAFETY: the copy runs only this thread's code and leaves by `_exit`, never
    // unwinding into the harness or running its parent's destructors.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        // SAFETY: `alarm` takes no pointer. It ends a copy that hangs.
        unsafe { libc::alarm(30) };
        let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
        // SAFETY: `_exit` runs none of the parent's exit handlers.
        unsafe { libc::_exit(i32::from(!held.unwrap_or(false))) };
    }

    let mut status = 0;
    // SAFETY: `pid` is this thread's own child, reaped once.
    assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);

    status == 0
}

#[cfg(test)]
mod tests {
    use super::{Floor, RuntimeFloorExtension, test_globals};
    use crate::extension::{Extension, ExtensionSet};

    #[test]
    fn the_floor_registers_as_a_php_native_extension_and_hands_over_its_parts() {
        let descriptor = RuntimeFloorExtension.descriptor();
        let mut registered = ExtensionSet::new()
            .add(RuntimeFloorExtension)
            .build()
            .expect("the floor builds");

        assert_eq!(descriptor.name().as_str(), "ripht-runtime-floor");
        assert!(registered.take_floor().is_some());
        assert!(registered.take_floor().is_none(), "the floor is taken once");
    }

    #[test]
    fn a_set_without_the_floor_hands_over_no_floor() {
        let mut registered = ExtensionSet::default().build().expect("the set builds");

        assert!(registered.take_floor().is_none());
    }

    #[test]
    fn reset_before_anything_opened_is_a_no_op() {
        let _globals = test_globals();
        let floor = Floor::new();

        floor.reset();
        floor.reset();
    }
}
