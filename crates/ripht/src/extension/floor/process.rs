//! [`EngineProcess`]: the handle a binary's `main` takes before anything else, so
//! the floor's process-wide state is wired in one known order.
//!
//! ```text
//! main
//! -> EngineProcess::enter(set)          first call; a fork child boots here and exits
//! -> fork_boot · fingerprint_secret     host policy, each set once
//! -> start(config)                      natives + engine + SIGPIPE ignored
//! -> observe_signals()                  optional: SIGINT/SIGTERM to PHP, then the exit
//!    or observe_signals_within(bound)   the same with the host's own stop bound
//!    or observe_signals_for_shutdown()  default drain and cleanup deadlines
//!    or observe_signals_with_cleanup(drain, cleanup)
//!                                      separate host drain and cleanup deadlines
//! -> … run PHP …
//! -> shutdown(grace)                    close every handle, join duplex handlers
//! ```
//!
//! On Windows the handle has no signal observation; everything else is the same.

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
use super::fork;
use super::mac::{FingerprintSecret, SecretError};
#[cfg(unix)]
use super::signals::{self, ObserveError, SignalShutdownWatch, SignalWatch};
use super::{Floor, ProcessFacts};
use crate::extension::RegisteredExtensions;

/// How long [`Drop`] waits for duplex handlers when [`EngineProcess::shutdown`] was
/// not called.
const DROP_GRACE: Duration = Duration::from_secs(1);

/// The first process signal and the absolute deadline fixed for its stop window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalStop {
    /// The signal that started the stop.
    pub signal: ObservedSignal,
    /// The absolute deadline established when the signal was framed.
    pub deadline: Instant,
}

/// A signal-triggered host shutdown with separate absolute drain and cleanup
/// deadlines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalShutdown {
    /// The signal that started the shutdown.
    pub signal: ObservedSignal,
    /// The last instant admitted work may continue.
    pub drain_deadline: Instant,
    /// The last instant shared by cleanup, joins, and reaping.
    pub cleanup_deadline: Instant,
}

/// Set by the first [`EngineProcess::enter`] that returns: it mirrors the engine,
/// which runs once per process.
static ENTERED: AtomicBool = AtomicBool::new(false);

/// The process that runs PHP with the runtime floor.
///
/// [`enter`](Self::enter) must be the first call in `main`, before any thread is
/// spawned: a process spawned by `ripht_process_run` is this same binary, and it
/// boots as a fork child from inside `enter`. The handle owns the runtime floor
/// the set registered — its reactor, offload pool, and duplex endpoints — and the
/// rest of what the floor keeps per process (the fork boot, the fingerprint secret)
/// is set through it once; [`shutdown`](Self::shutdown) (or `Drop`) closes what PHP
/// left open.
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
    /// Enters the engine process with the extension set this binary links.
    ///
    /// In a process spawned by `ripht_process_run` this boots the fork child and
    /// exits with its PHP's status; it never returns. Otherwise the handle takes the
    /// set's runtime floor, its duplex endpoints become openable and its offload jobs
    /// callable, and `ripht_process_run` stops refusing `fork_entry_unwired`. A
    /// second call is refused and its set dropped: the natives keep the first set's
    /// floor.
    ///
    /// Call it first in `main`, before any thread exists: the fork child removes
    /// its fork markers from the process environment here, and with another
    /// thread already running it refuses to boot and exits.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::AlreadyEntered`] on a second call.
    pub fn enter(registered: RegisteredExtensions) -> Result<Self, EngineProcessError> {
        Self::enter_with(registered, true)
    }

    /// Only an app with an explicit child program wires the linked worker entry.
    #[cfg(feature = "serve")]
    pub(crate) fn enter_linked_worker(
        registered: RegisteredExtensions,
    ) -> Result<Self, EngineProcessError> {
        Self::enter_with(registered, false)
    }

    #[cfg(feature = "serve")]
    pub(crate) fn enter_child(
        mut registered: RegisteredExtensions,
        config: SapiConfig,
        functions: Vec<ripht_php_sapi::native::OwnedFunction>,
        classes: Vec<ripht_php_sapi::native::OwnedClass>,
    ) -> ! {
        let floor = registered.take_floor();
        fork::run_child(registered, floor, config, functions, classes)
    }

    fn enter_with(
        mut registered: RegisteredExtensions,
        wire_fork: bool,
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

        if wire_fork && fork::is_fork_child() {
            fork::run_child(registered, floor, SapiConfig::new(), Vec::new(), Vec::new());
        }

        if ENTERED.swap(true, Ordering::AcqRel) {
            return Err(EngineProcessError::AlreadyEntered);
        }

        if let Some(floor) = &floor {
            floor.install(&registered);
        }

        if wire_fork {
            fork::wire_entry(&facts.fork);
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

    /// Sets what a fork child boots with. Until it is set, `ripht_process_run`
    /// refuses `fork_boot_unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::ForkBootAlreadySet`] on a second call and
    /// [`EngineProcessError::AutoloadPath`] for an invalid child program or limit.
    pub fn fork_boot(&self, boot: ForkBoot) -> Result<(), EngineProcessError> {
        let boot = boot.resolve(Path::new("."), false)?;

        if !fork::recorded_ini_fits(&self.facts.fork) {
            return Err(EngineProcessError::ForkIniBound);
        }

        if !fork::set_boot(&self.facts.fork, boot) {
            return Err(EngineProcessError::ForkBootAlreadySet);
        }

        Ok(())
    }

    /// Installs the key the operation-fingerprint natives MAC with. Until one is
    /// installed they refuse `secret_unavailable`. A fork child receives it over its
    /// private channel, never through the environment.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::Secret`] when a secret is already installed.
    pub fn fingerprint_secret(&self, secret: FingerprintSecret) -> Result<(), EngineProcessError> {
        self.facts
            .fingerprints
            .install(secret)
            .map_err(EngineProcessError::Secret)
    }

    /// Registers the set's native functions with `config`, starts the engine, and
    /// then, on Unix, ignores `SIGPIPE` process-wide.
    ///
    /// The caller chooses the SAPI name: `cli` for a command, `embed` for a worker.
    ///
    /// A fork child starts with this config's INI entries, `ignore_php_ini`,
    /// `ignore_cwd_ini` and `ini_path`, so it sees the same `auto_prepend_file`,
    /// `memory_limit` and the rest as this process. It is always the `cli` SAPI and
    /// has `max_execution_time` 0 at startup unless it is among the entries (a CLI
    /// request still runs with 0). It also inherits `executable_location`,
    /// `pretty_name` and `server_software`, and nothing a script changes later with
    /// `ini_set`. It compiles files without this config's compile transforms. When a
    /// fork boot is set and the entries and identity strings encode to more than
    /// 2 KiB, this returns [`EngineProcessError::ForkIniBound`].
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::Engine`] when the engine is already configured
    /// or does not start.
    pub fn start(&self, config: SapiConfig) -> Result<(), EngineProcessError> {
        self.start_with(config, Vec::new(), Vec::new())
    }

    /// [`start`](Self::start), with `owned` and `classes` registered beside the
    /// set's native functions in the same configuration call.
    pub(crate) fn start_with(
        &self,
        config: SapiConfig,
        owned: Vec<ripht_php_sapi::native::OwnedFunction>,
        classes: Vec<ripht_php_sapi::native::OwnedClass>,
    ) -> Result<(), EngineProcessError> {
        let inherited = config.clone();

        if fork::boot_is_set(&self.facts.fork) && !fork::InheritedIni::of(&inherited).fits() {
            return Err(EngineProcessError::ForkIniBound);
        }

        configure_engine_with(config, &self.registered, owned, classes)
            .map_err(EngineProcessError::Engine)?;
        fork::set_ini(&self.facts.fork, &inherited);
        Engine::start().map_err(EngineProcessError::Engine)?;
        #[cfg(unix)]
        ignore_sigpipe();

        Ok(())
    }

    /// How long PHP has to end its run after the first signal, unless the host
    /// sets its own with [`observe_signals_within`](Self::observe_signals_within).
    pub const DEFAULT_STOP_BOUND: Duration = Duration::from_secs(2);

    /// How long a signal-triggered host cleanup gets after admitted work ends,
    /// unless the host supplies its own bound.
    pub const DEFAULT_CLEANUP_BOUND: Duration = Duration::from_secs(1);

    /// The longest stop bound [`observe_signals_within`](Self::observe_signals_within)
    /// accepts. Past an hour the forced exit no longer bounds a stop in any
    /// useful sense, and the cap keeps the watcher's deadline arithmetic in range.
    pub const MAX_STOP_BOUND: Duration = Duration::from_secs(60 * 60);

    /// Observes SIGINT and SIGTERM for the rest of the process's life, with
    /// [`DEFAULT_STOP_BOUND`](Self::DEFAULT_STOP_BOUND).
    ///
    /// Call it after [`start`](Self::start), from a process that runs PHP on its
    /// main thread, and [`settle`](SignalWatch::settle) the watch when the run
    /// ends. The first signal is framed to PHP through the `"signals"` endpoint
    /// ([`SignalEndpoint`](super::SignalEndpoint)); with no subscriber, on a
    /// second signal, or when PHP has not ended its run within the stop bound,
    /// the process releases the floor and exits by the signal at once. A script's
    /// own `pcntl_signal` handler replaces Ripht's for its signal.
    ///
    /// A serve worker never calls this: its signals stay at their default
    /// action.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::SignalsObserved`] on a second call and
    /// [`EngineProcessError::Signals`] when the self-pipe, the watcher thread, or
    /// a handler cannot be set up.
    #[cfg(unix)]
    pub fn observe_signals(&self) -> Result<SignalWatch, EngineProcessError> {
        self.observe_signals_within(Self::DEFAULT_STOP_BOUND)
    }

    /// Hands PHP this process's argument and environment area for
    /// `cli_set_process_title()`, as php-cli does when it starts; the function
    /// itself comes with
    /// [`SapiConfig::cli_functions`](ripht_php_sapi::SapiConfig::cli_functions).
    /// Returns whether the title can be set. Only the first call captures; the
    /// change is process-wide and one-way.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::OtherThreads`] when another thread runs,
    /// since the capture replaces `environ`.
    ///
    /// # Safety
    ///
    /// On Linux the argument area the standard library reads becomes the
    /// title buffer: [`std::env::args`] returns the title and empty strings
    /// afterwards, and must not run on any thread while PHP may call
    /// `cli_set_process_title()`. Read the arguments first.
    pub unsafe fn capture_process_title(&self) -> Result<bool, EngineProcessError> {
        crate::process_env::while_single_threaded(|| {
            // SAFETY: only this thread runs, or the platform serializes
            // environment access (Windows); the caller keeps
            // `std::env::args` from racing a title write.
            unsafe { ripht_php_sapi::capture_process_title() }
        })
        .map_err(|error| EngineProcessError::OtherThreads(error.to_string()))
    }

    /// Whether a forced exit after a signal writes
    /// `ripht: SIGTERM, exiting without PHP shutdown` on stderr; on by default.
    /// `php` ends silently on the signal, so a php-compatible command turns it
    /// off.
    #[cfg(unix)]
    pub fn announce_forced_exit(&self, announce: bool) {
        signals::ANNOUNCE_FORCED_EXIT.store(announce, std::sync::atomic::Ordering::Release);
    }

    /// Observes SIGINT and SIGTERM as [`observe_signals`](Self::observe_signals)
    /// does, giving PHP `stop_bound` to end its run after the first signal
    /// before the exit is forced. A second SIGTERM or SIGINT still forces it at
    /// once. `observe_signals()` is `observe_signals_within(DEFAULT_STOP_BOUND)`.
    /// The bound travels to the watcher thread when it starts; nothing changes
    /// it afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::StopBound`] when `stop_bound` is zero or
    /// longer than [`MAX_STOP_BOUND`](Self::MAX_STOP_BOUND), before anything is
    /// installed, so a corrected call can follow; otherwise the errors of
    /// [`observe_signals`](Self::observe_signals).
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

    /// Observes SIGINT and SIGTERM with the default two-budget host shutdown:
    /// two seconds for admitted work and one second for cleanup.
    ///
    /// This is
    /// `observe_signals_with_cleanup(DEFAULT_STOP_BOUND, DEFAULT_CLEANUP_BOUND)`.
    ///
    /// # Errors
    ///
    /// Errors match [`observe_signals`](Self::observe_signals).
    #[cfg(unix)]
    pub fn observe_signals_for_shutdown(&self) -> Result<SignalShutdownWatch, EngineProcessError> {
        self.observe_signals_with_cleanup(Self::DEFAULT_STOP_BOUND, Self::DEFAULT_CLEANUP_BOUND)
    }

    /// Observes SIGINT and SIGTERM with separate drain and cleanup budgets.
    ///
    /// The first framed signal fixes the drain deadline. The watcher initially
    /// allows both complete budgets, so reaching the drain deadline does not skip
    /// cleanup. When [`SignalShutdownWatch::settle`] is called, it fixes the
    /// cleanup deadline at `min(now, drain_deadline) + cleanup_bound` and shortens
    /// the watcher's forced-exit deadline to that instant. A second signal forces
    /// the exit in either phase.
    ///
    /// # Errors
    ///
    /// Returns [`EngineProcessError::StopBound`] or
    /// [`EngineProcessError::CleanupBound`] when the corresponding budget is zero
    /// or longer than [`MAX_STOP_BOUND`](Self::MAX_STOP_BOUND), before signal
    /// handlers are installed. Other errors match [`observe_signals`](Self::observe_signals).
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

    /// The extension set this process entered with.
    #[must_use]
    pub fn registered(&self) -> &RegisteredExtensions {
        &self.registered
    }

    /// Opens the process-event capability scope for one PHP execution.
    ///
    /// Keep the returned guard through request shutdown. Senders may use the
    /// floor's captured runtime from any thread, including host threads that
    /// never enter the engine; waiter operations remain bound to this calling
    /// thread.
    ///
    /// # Errors
    ///
    /// Returns the capability runtime's scope, identity, or exhaustion error.
    #[cfg(unix)]
    pub fn capability_scope(&self) -> Result<CapabilityScope, CapabilityError> {
        self.facts.capabilities.enter()
    }

    /// What opens a capability scope around each request a worker serves.
    #[cfg(all(unix, feature = "serve"))]
    pub(crate) fn capability_scopes(
        &self,
    ) -> impl Fn() -> Result<CapabilityScope, CapabilityError> + Send + Sync + 'static {
        let capabilities = self.facts.capabilities.clone();
        move || capabilities.enter()
    }

    /// The runtime floor this process took from its set, when the set registered
    /// one.
    #[cfg(feature = "serve")]
    pub(crate) fn floor(&self) -> Option<&Floor> {
        self.floor.as_ref()
    }

    /// Closes every floor handle PHP left open, restores the standard descriptors'
    /// original flags, and waits up to `grace` for duplex handlers to finish.
    pub fn shutdown(mut self, grace: Duration) {
        self.finished = true;

        if let Some(floor) = &self.floor {
            floor.shutdown(grace);
        }
    }

    /// Closes every floor handle PHP left open, restores the standard descriptors'
    /// original flags, and waits until `deadline` for duplex handlers to finish.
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

/// What a fork child boots with: the Composer autoload file it requires before
/// calling `\Ripht\Runtime\ForkChild::main()`.
///
/// The path is host policy. It is never discovered by walking directories, and a
/// relative path is made absolute against the working directory when it is set. On
/// Windows a verbatim `\\?\` path is set in its plain form when one exists.
#[derive(Clone, Debug)]
pub struct ForkBoot {
    pub(super) autoload: PathBuf,
    pub(super) bootstrap: Option<PathBuf>,
    pub(super) entry: Option<String>,
    pub(super) max_active: usize,
    pub(super) prespawn: usize,
}

impl ForkBoot {
    /// A fork boot that requires `path`.
    pub fn autoload(path: impl Into<PathBuf>) -> Self {
        Self {
            autoload: path.into(),
            bootstrap: None,
            entry: None,
            max_active: 8,
            prespawn: 0,
        }
    }

    /// Require a PHP file after loading the autoloader, before invoking the entry.
    #[must_use]
    pub fn bootstrap(mut self, path: impl Into<PathBuf>) -> Self {
        self.bootstrap = Some(path.into());
        self
    }

    /// Invoke a public static method named as `Namespace\\Class::method`.
    #[must_use]
    pub fn entry(mut self, method: impl Into<String>) -> Self {
        self.entry = Some(method.into());
        self
    }

    /// Keep this many booted single-use children in each linked worker.
    /// Disabled by default. The count cannot exceed `max_active`.
    #[must_use]
    pub fn prespawn(mut self, count: usize) -> Self {
        self.prespawn = count;
        self
    }

    /// The maximum number of simultaneous tasks in each worker. Defaults to eight.
    #[must_use]
    pub fn max_active(mut self, limit: usize) -> Self {
        self.max_active = limit;
        self
    }

    pub(crate) fn resolve(mut self, root: &Path, linked: bool) -> Result<Self, EngineProcessError> {
        let invalid = |reason: &str| EngineProcessError::AutoloadPath(reason.to_owned());
        let mut length = 0;
        for file in std::iter::once(&mut self.autoload).chain(self.bootstrap.iter_mut()) {
            if file.as_os_str().is_empty() || file.as_os_str().as_encoded_bytes().contains(&0) {
                return Err(invalid("empty path or embedded NUL"));
            }
            *file = std::path::absolute(root.join(&*file)).map_err(|e| invalid(&e.to_string()))?;
            #[cfg(windows)]
            {
                *file = dunce::simplified(file.as_path()).to_path_buf();
            }
            if linked && !file.is_file() {
                return Err(invalid(&format!("{} is not a file", file.display())));
            }
            length += file.as_os_str().len();
        }
        if length > fork::MAX_AUTOLOAD_LENGTH {
            return Err(invalid("combined paths longer than 4096 bytes"));
        }
        if self.max_active == 0 || self.max_active > 256 {
            return Err(invalid("max_active must be between 1 and 256"));
        }
        if self.prespawn > self.max_active || self.prespawn > 0 && self.entry.is_none() {
            return Err(invalid(
                "prespawn requires a child entry and cannot exceed max_active",
            ));
        }
        match &self.entry {
            None if linked => return Err(invalid("child entry is required")),
            Some(entry) if !fork::valid_entry(entry) => {
                return Err(invalid("expected Class::method"));
            }
            _ => {}
        }
        Ok(self)
    }

    /// Resolved paths stay private when the host reports a worker mismatch.
    #[cfg(feature = "serve")]
    pub(crate) fn fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.autoload.as_os_str().as_encoded_bytes());
        hash.update([0]);
        if let Some(file) = &self.bootstrap {
            hash.update(file.as_os_str().as_encoded_bytes());
        }
        hash.update([0]);
        if let Some(entry) = &self.entry {
            hash.update(entry.as_bytes());
        }
        hash.update(self.max_active.to_be_bytes());
        hash.update(self.prespawn.to_be_bytes());
        format!("children:{:x}", hash.finalize())
    }

    /// The autoload file.
    #[must_use]
    pub fn autoload_path(&self) -> &Path {
        &self.autoload
    }
}

/// Why an [`EngineProcess`] step failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum EngineProcessError {
    /// [`EngineProcess::enter`] already ran in this process.
    AlreadyEntered,
    /// A fork boot is already set.
    ForkBootAlreadySet,
    /// The host's INI and identity strings encode to more than 2 KiB, which a fork
    /// child's preamble cannot carry. Raised by [`EngineProcess::start`] when a fork
    /// boot is set and by [`EngineProcess::fork_boot`] when the engine config is
    /// already recorded, so the failure is at startup and not at the first crossing.
    ForkIniBound,
    /// The child boot path or entry settings are invalid.
    AutoloadPath(String),
    /// The fingerprint secret could not be installed.
    Secret(SecretError),
    /// The engine could not be configured or started.
    Engine(SapiError),
    /// Signals are already observed in this process.
    SignalsObserved,
    /// Signal observation could not be set up.
    Signals(std::io::Error),
    /// The stop bound is zero or longer than [`EngineProcess::MAX_STOP_BOUND`].
    StopBound(Duration),
    /// The cleanup bound is zero or longer than [`EngineProcess::MAX_STOP_BOUND`].
    CleanupBound(Duration),
    /// Another thread ran, so a change to the whole process was refused.
    OtherThreads(String),
}

impl fmt::Display for EngineProcessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyEntered => formatter.write_str("the engine process was already entered"),
            Self::ForkBootAlreadySet => formatter.write_str("a fork boot is already set"),
            Self::ForkIniBound => formatter.write_str(
                "fork_ini_bound: the INI entries and identity strings exceed 2048 bytes",
            ),
            Self::AutoloadPath(reason) => write!(formatter, "fork boot: {reason}"),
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
            Self::Secret(error) => Some(error),
            Self::Engine(error) => Some(error),
            Self::Signals(error) => Some(error),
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

    ripht_php_sapi::native::configure_owned_classes(config, functions, owned, classes)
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

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::{EngineProcess, EngineProcessError, checked_cleanup_bound, checked_stop_bound};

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
