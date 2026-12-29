//! [`EngineProcess`]: process-wide startup and shutdown handle for binaries
//! running PHP with [`RuntimeFloorExtension`](super::RuntimeFloorExtension).
//!
//! Typical startup sequence in `main`:
//!
//! ```text
//! main
//! -> EngineProcess::enter(registered)    call first; PHP children boot and exit here
//! -> child_boot / fingerprint_secret     optional host policy (set once each)
//! -> start(config)                       register natives, start PHP, ignore SIGPIPE on Unix
//! -> observe_signals*()                  optional Unix SIGINT/SIGTERM delivery to PHP
//! -> ... execute PHP ...
//! -> shutdown(grace)                     close handles, restore stdio flags, join duplex handlers
//! ```
//!
//! On Windows, signal observation is omitted; all other steps are identical.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ripht_host::process::ObservedSignal;
#[cfg(unix)]
use ripht_host::process::capabilities::{CapabilityError, CapabilityScope};
use ripht_php_sapi::{Engine, SapiConfig, SapiError};

#[cfg(unix)]
use super::SignalSubscribers;
use super::children;
use super::mac::{FingerprintSecret, SecretError};
#[cfg(unix)]
use super::signals::{self, ObserveError, SignalShutdownWatch, SignalWatch};
use super::{Floor, ProcessFacts};
use crate::extension::RegisteredExtensions;

/// How long [`Drop`] waits for duplex handlers when [`EngineProcess::shutdown`] was
/// not called.
const DROP_GRACE: Duration = Duration::from_secs(1);

/// First received stop signal and the absolute deadline for cooperative
/// shutdown before forced exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalStop {
    /// The signal (`SIGINT` or `SIGTERM`) that triggered shutdown.
    pub signal: ObservedSignal,
    /// Absolute deadline by which cooperative shutdown must finish.
    pub deadline: Instant,
}

/// First received stop signal paired with separate absolute deadlines for
/// draining in-flight work and running cleanup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalShutdown {
    /// The signal (`SIGINT` or `SIGTERM`) that triggered shutdown.
    pub signal: ObservedSignal,
    /// Deadline for admitted work to finish draining.
    pub drain_deadline: Instant,
    /// Deadline shared by cleanup, thread joins, and child reaping.
    pub cleanup_deadline: Instant,
}

/// Set by the first [`EngineProcess::enter`] that returns: mirrors the
/// single-engine-per-process lifecycle.
static ENTERED: AtomicBool = AtomicBool::new(false);

/// Owns process-wide runtime floor state (handle reactor, offload pool, duplex
/// endpoints, child boot config, and HMAC secret) for a binary running PHP.
///
/// Call [`EngineProcess::enter`] at the very start of `main`, before spawning
/// any threads: child processes launched by `ripht_process_run` re-execute this
/// binary and boot inside `enter`. Call [`shutdown`](Self::shutdown) (or let
/// `EngineProcess` drop) when finished to close handles, restore stdio flags,
/// and wait for duplex handler threads to exit.
#[derive(Debug)]
pub struct EngineProcess {
    registered: RegisteredExtensions,
    floor: Option<Floor>,
    facts: Arc<ProcessFacts>,
    #[cfg(unix)]
    signal_subscribers: Arc<SignalSubscribers>,
    finished: bool,
}

impl EngineProcess {
    /// Initializes the runtime floor for this process using `registered`.
    ///
    /// Call this at the top of `main` before spawning any threads. If this
    /// process was spawned as a PHP child by `ripht_process_run`, `enter` runs
    /// the child script and exits the process without returning. The child
    /// removes its `RIPHT_CHILD_*` variables from the process environment here, and with
    /// another thread already running it refuses to boot and exits. Otherwise it
    /// installs the duplex endpoints and offload jobs from `registered`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::AlreadyEntered`] if called a second time
    /// in the same process.
    pub fn enter(registered: RegisteredExtensions) -> Result<Self, EngineProcessError> {
        if crate::process_env::is_php_child() {
            Self::enter_child(registered, SapiConfig::new(), Vec::new(), Vec::new());
        }

        Self::enter_parent(registered)
    }

    pub(crate) fn enter_child(
        mut registered: RegisteredExtensions,
        config: SapiConfig,
        functions: Vec<ripht_php_sapi::native::OwnedFunction>,
        classes: Vec<ripht_php_sapi::native::OwnedClass>,
    ) -> ! {
        let floor = registered.take_floor();
        children::run_child(registered, floor, config, functions, classes)
    }

    /// [`enter`](Self::enter) for a process that is not a PHP child.
    pub(crate) fn enter_parent(
        mut registered: RegisteredExtensions,
    ) -> Result<Self, EngineProcessError> {
        let floor = registered.take_floor();
        let facts = floor
            .as_ref()
            .map(Floor::facts)
            .unwrap_or_else(|| Arc::new(ProcessFacts::default()));
        #[cfg(unix)]
        let signal_subscribers = registered
            .take_signal_subscribers()
            .unwrap_or_else(|| Arc::new(SignalSubscribers::default()));

        if ENTERED.swap(true, Ordering::AcqRel) {
            return Err(EngineProcessError::AlreadyEntered);
        }

        if let Some(floor) = &floor {
            floor.install(&registered);
        }

        Ok(Self {
            registered,
            floor,
            facts,
            #[cfg(unix)]
            signal_subscribers,
            finished: false,
        })
    }

    /// Configures how child processes spawned by `ripht_process_run` boot PHP.
    ///
    /// Until set, `ripht_process_run` refuses with `child_boot_unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::ChildBootAlreadySet`] if already set,
    /// [`EngineProcessError::ChildIniTooLarge`] if the recorded PHP INI config
    /// exceeds 2,048 bytes, [`EngineProcessError::ChildCompileTransforms`] if
    /// PHP started with compile transforms, or
    /// [`EngineProcessError::InvalidChildBoot`] if any path, entry name, or pool
    /// limit in `boot` is invalid.
    pub fn child_boot(&self, boot: ChildBoot) -> Result<(), EngineProcessError> {
        let boot = boot.resolve(Path::new("."), false)?;

        if children::recorded_compile_transforms(&self.facts.children) {
            return Err(EngineProcessError::ChildCompileTransforms);
        }

        if !children::recorded_ini_fits(&self.facts.children) {
            return Err(EngineProcessError::ChildIniTooLarge);
        }

        if !children::set_boot(&self.facts.children, boot) {
            return Err(EngineProcessError::ChildBootAlreadySet);
        }

        Ok(())
    }

    /// Installs the process-local HMAC key used by `ripht_fingerprint_mint` and
    /// `ripht_fingerprint_verify`.
    ///
    /// Until a secret is installed, both PHP functions fail closed with
    /// `secret_unavailable`. PHP children receive the key over their private
    /// socket preamble rather than through environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::Secret`] if a secret is already installed.
    pub fn fingerprint_secret(&self, secret: FingerprintSecret) -> Result<(), EngineProcessError> {
        self.facts
            .fingerprints
            .install(secret)
            .map_err(EngineProcessError::Secret)
    }

    /// Registers all native PHP functions from the entered extension set with
    /// `config`, starts the embedded PHP engine, and ignores `SIGPIPE` on Unix.
    ///
    /// Pass `sapi_name("cli")` for CLI commands or `sapi_name("embed")` for
    /// HTTP workers. Child processes spawned by `ripht_process_run` inherit
    /// `config`'s INI entries, `php.ini` discovery flags, `executable_location`,
    /// `pretty_name`, and `server_software` (encoded within 2,048 bytes).
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::ChildIniTooLarge`] if a child boot is set and
    /// `config`'s inherited INI data exceeds 2,048 bytes,
    /// [`EngineProcessError::ChildCompileTransforms`] if a child boot is set and
    /// `config` has compile transforms, or [`EngineProcessError::Engine`] if
    /// PHP configuration or startup fails.
    pub fn start(&self, config: SapiConfig) -> Result<(), EngineProcessError> {
        if children::boot_is_set(&self.facts.children)
            && config.compile_transform_identity().is_some()
        {
            return Err(EngineProcessError::ChildCompileTransforms);
        }

        self.start_with(config, Vec::new(), Vec::new())
    }

    /// [`start`](Self::start), with `owned` and `classes` registered beside the
    /// set's native functions in the same configuration call. The children of a
    /// linked worker register the compile transforms in `config` themselves.
    pub(crate) fn start_with(
        &self,
        config: SapiConfig,
        owned: Vec<ripht_php_sapi::native::OwnedFunction>,
        classes: Vec<ripht_php_sapi::native::OwnedClass>,
    ) -> Result<(), EngineProcessError> {
        let inherited = config.clone();

        if children::boot_is_set(&self.facts.children)
            && !children::InheritedIni::of(&inherited).fits()
        {
            return Err(EngineProcessError::ChildIniTooLarge);
        }

        configure_engine_with(config, &self.registered, owned, classes)
            .map_err(EngineProcessError::Engine)?;
        children::set_start(&self.facts.children, &inherited);
        Engine::start().map_err(EngineProcessError::Engine)?;
        #[cfg(unix)]
        ignore_sigpipe();

        Ok(())
    }

    /// Default cooperative shutdown window (2 seconds) after the first signal
    /// when calling [`observe_signals`](Self::observe_signals).
    pub const DEFAULT_STOP_BOUND: Duration = Duration::from_secs(2);

    /// Default cleanup window (1 second) after draining ends when calling
    /// [`observe_signals_for_shutdown`](Self::observe_signals_for_shutdown).
    pub const DEFAULT_CLEANUP_BOUND: Duration = Duration::from_secs(1);

    /// Maximum stop or cleanup bound (1 hour) accepted by signal observation
    /// methods.
    pub const MAX_STOP_BOUND: Duration = Duration::from_secs(60 * 60);

    /// Installs Unix `SIGINT` and `SIGTERM` observation using
    /// [`DEFAULT_STOP_BOUND`](Self::DEFAULT_STOP_BOUND).
    ///
    /// Call after [`start`](Self::start) in CLI or standalone processes running
    /// PHP on the main thread (HTTP serve workers leave default signal handling
    /// intact). Forwarded signals arrive in PHP via [`SignalEndpointExtension`](super::SignalEndpointExtension);
    /// if no subscriber is connected, a second signal arrives, or the stop
    /// window expires, the process releases floor handles and exits by the
    /// signal. Call [`SignalWatch::settle`] when PHP finishes.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::SignalsObserved`] if already observing, or
    /// [`EngineProcessError::Signals`] if pipe, thread, or handler setup fails.
    #[cfg(unix)]
    pub fn observe_signals(&self) -> Result<SignalWatch, EngineProcessError> {
        self.observe_signals_within(Self::DEFAULT_STOP_BOUND)
    }

    /// Captures the process `argv`/`environ` memory region so PHP's
    /// `cli_set_process_title()` can update the visible process title.
    ///
    /// Returns `Ok(true)` if title changes are supported on this platform. Only
    /// the first call performs capture; subsequent calls are no-ops.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::OtherThreads`] if another thread is
    /// already running (capture replaces `environ`).
    ///
    /// # Safety
    ///
    /// On Linux, `argv` storage becomes the mutable process-title buffer: read
    /// [`std::env::args`] **before** calling this, and do not read
    /// `std::env::args` concurrently while PHP may call
    /// `cli_set_process_title()`.
    pub unsafe fn capture_process_title(&self) -> Result<bool, EngineProcessError> {
        crate::process_env::while_single_threaded(|| {
            // SAFETY: only this thread runs, or the platform serializes
            // environment access (Windows); the caller keeps
            // `std::env::args` from racing a title write.
            unsafe { ripht_php_sapi::capture_process_title() }
        })
        .map_err(|error| EngineProcessError::OtherThreads(error.to_string()))
    }

    /// Controls whether a forced signal exit prints
    /// `ripht: SIGTERM, exiting without PHP shutdown` to stderr (default:
    /// `true`). Turn off for drop-in `php` CLI compatibility.
    #[cfg(unix)]
    pub fn announce_forced_exit(&self, announce: bool) {
        signals::ANNOUNCE_FORCED_EXIT.store(announce, std::sync::atomic::Ordering::Release);
    }

    /// Sets the function a forced signal exit calls first, on Ripht's signal
    /// thread, for example to give the terminal back. The first one set stays.
    ///
    /// PHP may still run on its own thread. The process ends once `run` returns.
    #[cfg(unix)]
    pub fn before_forced_exit(&self, run: fn()) {
        let _ = signals::BEFORE_FORCED_EXIT.set(run);
    }

    /// Installs Unix `SIGINT` and `SIGTERM` observation with a custom
    /// cooperative `stop_bound` before forced exit.
    ///
    /// A second signal still forces immediate exit.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::StopBound`] if `stop_bound` is zero or
    /// exceeds [`MAX_STOP_BOUND`](Self::MAX_STOP_BOUND) (without installing
    /// handlers), or the errors of [`observe_signals`](Self::observe_signals).
    #[cfg(unix)]
    pub fn observe_signals_within(
        &self,
        stop_bound: Duration,
    ) -> Result<SignalWatch, EngineProcessError> {
        let stop_bound = checked_stop_bound(stop_bound)?;

        signals::observe(
            stop_bound,
            None,
            self.floor.as_ref(),
            Arc::clone(&self.signal_subscribers),
        )
        .map_err(|error| match error {
            ObserveError::AlreadyObserved => EngineProcessError::SignalsObserved,
            ObserveError::Setup(error) => EngineProcessError::Signals(error),
        })
    }

    /// Installs Unix `SIGINT` and `SIGTERM` observation with separate default
    /// drain (2 s) and cleanup (1 s) budgets.
    ///
    /// Equivalent to
    /// `observe_signals_with_cleanup(DEFAULT_STOP_BOUND, DEFAULT_CLEANUP_BOUND)`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`observe_signals`](Self::observe_signals).
    #[cfg(unix)]
    pub fn observe_signals_for_shutdown(&self) -> Result<SignalShutdownWatch, EngineProcessError> {
        self.observe_signals_with_cleanup(Self::DEFAULT_STOP_BOUND, Self::DEFAULT_CLEANUP_BOUND)
    }

    /// Installs Unix `SIGINT` and `SIGTERM` observation with explicit
    /// `stop_bound` (drain) and `cleanup_bound` (teardown) budgets.
    ///
    /// The first signal fixes the drain deadline. When
    /// [`SignalShutdownWatch::settle`] is called after admitted work finishes,
    /// the forced-exit deadline shortens to `min(now, drain_deadline) + cleanup_bound`.
    /// A second signal forces immediate exit in either phase.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::StopBound`] or
    /// [`EngineProcessError::CleanupBound`] if either budget is zero or exceeds
    /// [`MAX_STOP_BOUND`](Self::MAX_STOP_BOUND), or the errors of
    /// [`observe_signals`](Self::observe_signals).
    #[cfg(unix)]
    pub fn observe_signals_with_cleanup(
        &self,
        stop_bound: Duration,
        cleanup_bound: Duration,
    ) -> Result<SignalShutdownWatch, EngineProcessError> {
        let stop_bound = checked_stop_bound(stop_bound)?;
        let cleanup_bound = checked_cleanup_bound(cleanup_bound)?;

        signals::observe(
            stop_bound,
            Some(cleanup_bound),
            self.floor.as_ref(),
            Arc::clone(&self.signal_subscribers),
        )
        .map(|watch| SignalShutdownWatch::new(watch, cleanup_bound))
        .map_err(|error| match error {
            ObserveError::AlreadyObserved => EngineProcessError::SignalsObserved,
            ObserveError::Setup(error) => EngineProcessError::Signals(error),
        })
    }

    /// Returns the [`RegisteredExtensions`] this process entered with.
    #[must_use]
    pub fn registered(&self) -> &RegisteredExtensions {
        &self.registered
    }

    /// Opens a Unix process-event capability scope for one PHP execution.
    ///
    /// Hold the returned [`CapabilityScope`] until PHP request teardown
    /// completes. Waiter operations stay bound to the calling thread; sender
    /// notifications may be sent from any thread.
    ///
    /// # Errors
    ///
    /// Returns [`CapabilityError`] if a scope is already active or process
    /// identity initialization fails.
    #[cfg(unix)]
    pub fn capability_scope(&self) -> Result<CapabilityScope, CapabilityError> {
        self.facts.capabilities.enter()
    }

    /// Opens a capability scope around each request served by a worker.
    #[cfg(all(unix, feature = "serve"))]
    pub(crate) fn capability_scopes(
        &self,
    ) -> impl Fn() -> Result<CapabilityScope, CapabilityError> + Send + Sync + 'static {
        let capabilities = self.facts.capabilities.clone();
        move || capabilities.enter()
    }

    /// Returns the runtime floor owned by this process, if registered.
    #[cfg(feature = "serve")]
    pub(crate) fn floor(&self) -> Option<&Floor> {
        self.floor.as_ref()
    }

    /// Closes open runtime floor handles, restores original standard-stream
    /// flags, and waits up to `grace` for duplex handler threads to finish.
    pub fn shutdown(mut self, grace: Duration) {
        self.finished = true;

        if let Some(floor) = &self.floor {
            floor.shutdown(grace);
        }
    }

    /// Closes open runtime floor handles, restores original standard-stream
    /// flags, and waits until `deadline` for duplex handler threads to finish.
    pub fn shutdown_by(mut self, deadline: Instant) {
        self.finish(deadline);
    }

    fn finish(&mut self, deadline: Instant) {
        self.finished = true;

        if let Some(floor) = &self.floor {
            floor.shutdown_by(deadline);
        }
    }
}

impl Drop for EngineProcess {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(super::deadline_after(DROP_GRACE));
        }
    }
}

/// The most children [`ChildBoot::max_active`] and [`ChildBoot::prespawn`] accept.
const MAX_CHILDREN: usize = 256;

/// How PHP children started by `ripht_process_run` boot, and how many run at once.
///
/// Every child loads the Composer autoload file, then an optional PHP bootstrap
/// file, and calls one public static PHP method. It serves one task and ends.
///
/// Children still running when their request or script ends are ended with it.
/// A child that starts children passes this configuration on, its limit included.
///
/// Paths are resolved against the application root (or current working
/// directory for standalone [`EngineProcess::child_boot`]); combined path length
/// cannot exceed 4,096 bytes.
#[derive(Clone, Debug)]
pub struct ChildBoot {
    pub(super) autoload: PathBuf,
    pub(super) bootstrap: Option<PathBuf>,
    pub(super) entry: String,
    /// `None` sets no limit.
    pub(super) max_active: Option<usize>,
    pub(super) prespawn: usize,
    /// The directory the parent unpacked its embedded application under.
    pub(crate) embedded_cache: Option<PathBuf>,
}

impl ChildBoot {
    /// Creates a child boot configuration starting from the Composer autoload
    /// file at `autoload` and invoking the public static PHP method `entry`
    /// (`Class::method` or `Namespace\Class::method`, with or without a leading
    /// `\`) for each child task (default `max_active = 8`, `prespawn = 0`).
    pub fn new(autoload: impl Into<PathBuf>, entry: impl Into<String>) -> Self {
        Self {
            autoload: autoload.into(),
            bootstrap: None,
            entry: entry.into(),
            max_active: Some(8),
            prespawn: 0,
            embedded_cache: None,
        }
    }

    /// Returns whether [`ChildBoot::new`] can take `entry`: a class and a method
    /// that PHP can declare. `self`, `static` and `parent` name no class here.
    #[must_use]
    pub fn is_valid_entry(entry: &str) -> bool {
        children::checked_entry(entry).is_ok()
    }

    /// Requires a PHP bootstrap script after loading the autoloader and before
    /// invoking the child entry method.
    #[must_use]
    pub fn bootstrap(mut self, path: impl Into<PathBuf>) -> Self {
        self.bootstrap = Some(path.into());
        self
    }

    /// Keeps `count` pre-booted single-use child processes warm in each linked
    /// worker (default: `0`). Cannot exceed `max_active`, or 256 without a limit.
    ///
    /// When one fails to start, the worker writes the reason to its stderr and
    /// tries again after a pause that grows from 100 milliseconds to 10 seconds.
    /// Until one is ready, `ripht_process_run` starts a new child.
    #[must_use]
    pub fn prespawn(mut self, count: usize) -> Self {
        self.prespawn = count;
        self
    }

    /// Sets how many children one process may run at once (1–256, default: `8`).
    ///
    /// Past the limit `ripht_process_run` returns `child_capacity`. A child that
    /// ended no longer counts, even before PHP calls `ripht_process_reap`. It may
    /// still run for a moment after its reply ended, so PHP that starts the next child
    /// at the limit calls `ripht_process_reap` first.
    #[must_use]
    pub fn max_active(mut self, limit: usize) -> Self {
        self.max_active = Some(limit);
        self
    }

    /// Lets one process run any number of children at once, for a command whose
    /// user chose the script. A server keeps a limit, because any visitor can
    /// make it start a child.
    #[must_use]
    pub fn unlimited(mut self) -> Self {
        self.max_active = None;
        self
    }

    pub(crate) fn resolve(mut self, root: &Path, linked: bool) -> Result<Self, EngineProcessError> {
        let invalid = |reason: &str| EngineProcessError::InvalidChildBoot(reason.to_owned());
        let mut length = 0;
        for file in std::iter::once(&mut self.autoload).chain(self.bootstrap.iter_mut()) {
            if file.as_os_str().is_empty() || file.as_os_str().as_encoded_bytes().contains(&0) {
                return Err(invalid("empty path or embedded NUL"));
            }
            let absolute = std::path::absolute(root.join(&*file)).map_err(|error| {
                invalid(&format!("no absolute path for {}: {error}", file.display()))
            })?;
            *file = ripht_php_sapi::php_path(&absolute).into_owned();
            if linked && !file.is_file() {
                return Err(invalid(&format!("{} is not a file", file.display())));
            }
            length += file.as_os_str().len();
        }
        if length > children::MAX_AUTOLOAD_LENGTH {
            return Err(invalid("combined paths longer than 4096 bytes"));
        }
        if self
            .max_active
            .is_some_and(|limit| !(1..=MAX_CHILDREN).contains(&limit))
        {
            return Err(invalid("max_active must be between 1 and 256"));
        }
        let most = self.max_active.unwrap_or(MAX_CHILDREN);
        if self.prespawn > most {
            return Err(invalid(&format!("prespawn must be at most {most}")));
        }
        self.entry = match children::checked_entry(&self.entry) {
            Ok(entry) => entry.to_owned(),
            Err(problem) => {
                return Err(invalid(&format!(
                    "entry `{}` cannot run: {problem}. Pass a public static method as Class::method or Namespace\\Class::method",
                    self.entry
                )));
            }
        };
        Ok(self)
    }

    /// Resolved paths stay private when the host reports a worker mismatch.
    /// Those inside `root` count from there, so every release of an app has
    /// the same fingerprint.
    #[cfg(feature = "serve")]
    pub(crate) fn fingerprint(&self, root: &Path) -> String {
        use sha2::{Digest, Sha256};
        let root = ripht_php_sapi::php_path(root);
        let inside = |file: &Path| file.strip_prefix(&root).unwrap_or(file).to_owned();
        let mut hash = Sha256::new();
        hash.update(inside(&self.autoload).as_os_str().as_encoded_bytes());
        hash.update([0]);
        if let Some(file) = &self.bootstrap {
            hash.update(inside(file).as_os_str().as_encoded_bytes());
        }
        hash.update([0]);
        hash.update(self.entry.as_bytes());
        hash.update(self.max_active.unwrap_or(0).to_be_bytes());
        hash.update(self.prespawn.to_be_bytes());
        format!("children:{:x}", hash.finalize())
    }
}

/// Error returned by [`EngineProcess`] startup, configuration, or signal
/// observation methods.
#[derive(Debug)]
#[non_exhaustive]
pub enum EngineProcessError {
    /// [`EngineProcess::enter`] was already called in this process.
    AlreadyEntered,
    /// [`EngineProcess::child_boot`] was already called in this process.
    ChildBootAlreadySet,
    /// Inherited PHP INI entries, identity strings, and the names and cache keys
    /// of compile transforms encode to more than 2,048 bytes, exceeding the
    /// child preamble limit.
    ChildIniTooLarge,
    /// The PHP children of a child boot would compile their files without this
    /// process's compile transforms.
    ChildCompileTransforms,
    /// One of the [`ChildBoot`] paths, entry names, or concurrency settings is invalid.
    InvalidChildBoot(String),
    /// Installing the HMAC fingerprint secret failed.
    Secret(SecretError),
    /// Configuring or starting the embedded PHP engine failed.
    Engine(SapiError),
    /// Signal observation was already started in this process.
    SignalsObserved,
    /// Setting up the self-pipe, signal handlers, or watcher thread failed.
    Signals(std::io::Error),
    /// The stop budget was zero or exceeded [`EngineProcess::MAX_STOP_BOUND`].
    StopBound(Duration),
    /// The cleanup budget was zero or exceeded [`EngineProcess::MAX_STOP_BOUND`].
    CleanupBound(Duration),
    /// Another thread was already running when a single-threaded process-wide
    /// operation (such as capturing the process title) was attempted.
    OtherThreads(String),
}

impl fmt::Display for EngineProcessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyEntered => formatter.write_str("the engine process was already entered"),
            Self::ChildBootAlreadySet => formatter.write_str("a child boot is already set"),
            Self::ChildIniTooLarge => formatter.write_str(
                "child_ini_too_large: the INI entries, identity strings and compile transforms exceed 2048 bytes",
            ),
            Self::ChildCompileTransforms => formatter.write_str(
                "a child boot and compile transforms cannot be combined: the PHP children would compile without the transforms",
            ),
            Self::InvalidChildBoot(reason) => write!(formatter, "child boot: {reason}"),
            Self::Secret(error) => write!(formatter, "fingerprint secret: {error}"),
            Self::Engine(error) => write!(formatter, "engine: {error}"),
            Self::SignalsObserved => formatter.write_str("signals are already observed"),
            Self::Signals(error) => write!(formatter, "signal observation: {error}"),
            Self::StopBound(bound) => write!(
                formatter,
                "stop bound {bound:?}: must be more than zero and at most {:?}",
                EngineProcess::MAX_STOP_BOUND
            ),
            Self::CleanupBound(bound) => write!(
                formatter,
                "cleanup bound {bound:?}: must be more than zero and at most {:?}",
                EngineProcess::MAX_STOP_BOUND
            ),
            Self::OtherThreads(reason) => formatter.write_str(reason),
        }
    }
}

impl Error for EngineProcessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Secret(error) => error.source(),
            Self::Engine(error) => error.source(),
            Self::Signals(error) => error.source(),
            _ => None,
        }
    }
}

/// `stop_bound` when it is more than zero and at most
/// [`EngineProcess::MAX_STOP_BOUND`].
#[cfg(unix)]
fn checked_stop_bound(stop_bound: Duration) -> Result<Duration, EngineProcessError> {
    if stop_bound.is_zero() || stop_bound > EngineProcess::MAX_STOP_BOUND {
        return Err(EngineProcessError::StopBound(stop_bound));
    }

    Ok(stop_bound)
}

/// `cleanup_bound` when it is more than zero and at most
/// [`EngineProcess::MAX_STOP_BOUND`].
#[cfg(unix)]
fn checked_cleanup_bound(cleanup_bound: Duration) -> Result<Duration, EngineProcessError> {
    if cleanup_bound.is_zero() || cleanup_bound > EngineProcess::MAX_STOP_BOUND {
        return Err(EngineProcessError::CleanupBound(cleanup_bound));
    }

    Ok(cleanup_bound)
}

/// Configures the engine with the set's native functions and the app's typed classes and functions.
pub(super) fn configure_engine_with(
    config: SapiConfig,
    registered: &RegisteredExtensions,
    extra: Vec<ripht_php_sapi::native::OwnedFunction>,
    classes: Vec<ripht_php_sapi::native::OwnedClass>,
) -> Result<(), SapiError> {
    let functions = registered.native_functions();
    let mut owned = registered.owned_native_functions().to_vec();
    owned.extend(extra);

    if functions.is_empty() && owned.is_empty() && classes.is_empty() {
        return Engine::configure(config);
    }

    ripht_php_sapi::native::Registrations::new()
        .functions(functions)
        .owned_functions(owned)
        .owned_classes(classes)
        .configure(config)
}

/// Ignores `SIGPIPE` process-wide, so a closed reader of a std-stream handle never
/// kills the process. Runs after `Engine::start`, whose bring-up may reset it.
#[cfg(unix)]
pub(crate) fn ignore_sigpipe() {
    // SAFETY: `signal` only sets this process's disposition for SIGPIPE; it touches
    // no Rust memory, and SIG_IGN installs no handler that could run Rust code.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::path::Path;

    use super::ChildBoot;

    #[test]
    fn a_child_loads_its_files_from_a_network_share() {
        let boot = ChildBoot::new("Task.php", "Task::run")
            .resolve(Path::new(r"\\?\UNC\files\app"), false)
            .unwrap();

        assert_eq!(boot.autoload, Path::new(r"\\files\app\Task.php"));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::{
        ChildBoot, EngineProcess, EngineProcessError, checked_cleanup_bound, checked_stop_bound,
    };

    fn resolved_entry(entry: &str) -> Result<String, String> {
        ChildBoot::new("vendor/autoload.php", entry)
            .resolve(Path::new("/app"), false)
            .map(|boot| boot.entry)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_child_entry_is_a_class_and_a_method() {
        for entry in ["Task::run", r"App\Task::run", r"App\Tâche::list"] {
            assert!(ChildBoot::is_valid_entry(entry), "{entry}");
            assert_eq!(resolved_entry(entry).as_deref(), Ok(entry));
        }
        assert!(ChildBoot::is_valid_entry(r"\App\Task::run"));
        assert_eq!(
            resolved_entry(r"\App\Task::run").as_deref(),
            Ok(r"App\Task::run")
        );
    }

    #[test]
    fn a_child_entry_php_cannot_call_is_refused_by_name() {
        for entry in [
            "",
            "run",
            "Task",
            "Task::",
            "::run",
            r"\\App\Task::run",
            r"App\\Task::run",
            "Task::run::now",
            "Task::1st",
            "self::run",
            "Static::run",
            "PARENT::run",
        ] {
            assert!(!ChildBoot::is_valid_entry(entry), "{entry}");
            let refusal = resolved_entry(entry).expect_err("refused");
            assert!(
                refusal.contains(&format!("`{entry}`"))
                    && refusal.contains(r"Namespace\Class::method"),
                "{refusal}"
            );
        }
    }

    #[cfg(feature = "serve")]
    #[test]
    fn a_child_boot_has_one_fingerprint_in_every_release() {
        let releases = tempfile::tempdir().expect("releases");
        let fingerprint = |release: &str, autoload: &str| {
            let root = releases.path().join(release);
            std::fs::create_dir_all(root.join("vendor")).expect("vendor");
            std::fs::write(root.join(autoload), "<?php").expect("autoload");

            super::ChildBoot::new(autoload, "App\\Child::main")
                .resolve(&root, true)
                .expect("boot")
                .fingerprint(&root)
        };

        let first = fingerprint("release-a", "vendor/autoload.php");

        assert_eq!(first, fingerprint("release-b", "vendor/autoload.php"));
        assert_ne!(first, fingerprint("release-b", "vendor/other.php"));
    }

    #[test]
    fn the_default_stop_bound_is_two_seconds() {
        assert_eq!(EngineProcess::DEFAULT_STOP_BOUND, Duration::from_secs(2));
        assert_eq!(
            checked_stop_bound(EngineProcess::DEFAULT_STOP_BOUND).ok(),
            Some(EngineProcess::DEFAULT_STOP_BOUND)
        );
    }

    #[test]
    fn the_default_cleanup_bound_is_one_second() {
        assert_eq!(EngineProcess::DEFAULT_CLEANUP_BOUND, Duration::from_secs(1));
        assert_eq!(
            checked_cleanup_bound(EngineProcess::DEFAULT_CLEANUP_BOUND).ok(),
            Some(EngineProcess::DEFAULT_CLEANUP_BOUND)
        );
    }

    #[test]
    fn a_positive_stop_bound_up_to_the_maximum_is_accepted() {
        for bound in [
            Duration::from_nanos(1),
            Duration::from_millis(500),
            EngineProcess::MAX_STOP_BOUND,
        ] {
            assert_eq!(checked_stop_bound(bound).ok(), Some(bound));
        }
    }

    #[test]
    fn a_zero_or_overlong_stop_bound_is_refused() {
        for bound in [
            Duration::ZERO,
            EngineProcess::MAX_STOP_BOUND + Duration::from_nanos(1),
            Duration::MAX,
        ] {
            let refused = checked_stop_bound(bound).expect_err("the bound is refused");

            assert!(
                matches!(refused, EngineProcessError::StopBound(refused) if refused == bound),
                "{refused:?}"
            );
            assert!(refused.to_string().starts_with("stop bound "), "{refused}");
        }
    }

    #[test]
    fn cleanup_bounds_have_the_same_finite_positive_limit() {
        for bound in [Duration::from_nanos(1), EngineProcess::MAX_STOP_BOUND] {
            assert_eq!(checked_cleanup_bound(bound).ok(), Some(bound));
        }

        for bound in [
            Duration::ZERO,
            EngineProcess::MAX_STOP_BOUND + Duration::from_nanos(1),
            Duration::MAX,
        ] {
            let refused = checked_cleanup_bound(bound).expect_err("the bound is refused");

            assert!(
                matches!(refused, EngineProcessError::CleanupBound(refused) if refused == bound),
                "{refused:?}"
            );
            assert!(
                refused.to_string().starts_with("cleanup bound "),
                "{refused}"
            );
        }
    }
}
