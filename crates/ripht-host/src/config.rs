//! Configuration for request routing and the PHP worker pool.
//!
//! - [`ResolverConfig`] controls how incoming URLs map to static files under
//!   `public/` versus PHP scripts, including precompressed `.br`/`.gz`/`.zst`
//!   assets, hidden files, symlinks, byte ranges, and conditional requests.
//! - [`PoolConfig`] (built via [`PoolConfigBuilder`]) controls the fixed pool
//!   of PHP worker processes: how many workers run, how many requests queue
//!   before answering `503`, how many requests each worker serves before
//!   recycling, timeouts, memory limits, restart rules, and whether workers
//!   start by forking or spawning fresh processes.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

/// Rules for mapping an HTTP request to a static file or a PHP script.
///
/// Consumed by [`ServeResolver::new`](crate::ServeResolver::new).
/// [`Default::default`] gives the standard front-controller layout used by
/// modern PHP applications: static files under `public/` are served directly
/// for `GET` and `HEAD`, `.php` files under `public/` run as PHP in any letter
/// case, hidden path segments like `/.env` are refused, symlinks cannot escape
/// `public/`, and any unmatched path falls back to `public/index.php`.
///
/// | Field | Default |
/// |---|---|
/// | `public_root` | `public` |
/// | `entry` | `public/index.php` |
/// | `mode` | [`ServeMode::FrontController`] |
/// | `index` | `["index.php", "index.html"]` |
/// | `try_files` | `["{path}", "{path}/", "{entry}"]` |
/// | `hidden_files` | [`HiddenFiles::Deny`] |
/// | `symlinks` | [`SymlinkPolicy::DenyEscape`] |
/// | `precompressed` | [`Br`](PrecompressedEncoding::Br), [`Gz`](PrecompressedEncoding::Gz), [`Zst`](PrecompressedEncoding::Zst) |
/// | `range` | `true` |
/// | `conditional` | `true` |
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use ripht_host::{HiddenFiles, ResolverConfig, ServeMode};
///
/// let mut config = ResolverConfig::default();
/// config.public_root = PathBuf::from("web");
/// config.entry = PathBuf::from("web/index.php");
/// config.mode = ServeMode::FrontController;
/// config.hidden_files = HiddenFiles::Deny;
/// ```
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolverConfig {
    /// Public web root directory, relative to the project root (default: `"public"`).
    pub public_root: PathBuf,
    /// Front-controller PHP script, relative to the project root (default: `"public/index.php"`).
    pub entry: PathBuf,
    /// How request paths map to PHP scripts and static files.
    pub mode: ServeMode,
    /// Directory index filenames tried in order when a request targets a directory.
    pub index: Vec<String>,
    /// Ordered lookup templates (`"{path}"`, `"{path}/"`, `"{entry}"`, or `"/index.php"`),
    /// equivalent to nginx's `try_files`.
    pub try_files: Vec<String>,
    /// Whether path segments starting with `.` (such as `/.env`) are refused or allowed.
    pub hidden_files: HiddenFiles,
    /// Whether symbolic links inside `public_root` are followed.
    pub symlinks: SymlinkPolicy,
    /// Precompressed sibling files (`.br`, `.gz`, `.zst`) checked in server preference order
    /// when the client sends `Accept-Encoding`.
    pub precompressed: Vec<PrecompressedEncoding>,
    /// Whether single byte-range (`Range` / `206 Partial Content`) static responses are enabled.
    pub range: bool,
    /// Whether `ETag` / `Last-Modified` conditional requests (`304 Not Modified`, `412`) are enabled.
    pub conditional: bool,
    /// Optional router script run first for every request in [`ServeMode::DevelopmentServer`],
    /// matching `php -S <addr> <router.php>`. May be relative to the project root or absolute,
    /// and may live outside `public_root`.
    pub router: Option<PathBuf>,
    /// Fixed `SERVER_NAME` value exposed to PHP in [`ServeMode::DevelopmentServer`],
    /// matching the host passed to `php -S` regardless of the request's `Host` header.
    pub server_name: Option<String>,
}

impl Default for ResolverConfig {
    fn default() -> Self {
        Self {
            public_root: PathBuf::from("public"),
            entry: PathBuf::from("public/index.php"),
            mode: ServeMode::FrontController,
            index: vec!["index.php".to_string(), "index.html".to_string()],
            try_files: vec![
                "{path}".to_string(),
                "{path}/".to_string(),
                "{entry}".to_string(),
            ],
            hidden_files: HiddenFiles::Deny,
            symlinks: SymlinkPolicy::DenyEscape,
            precompressed: vec![
                PrecompressedEncoding::Br,
                PrecompressedEncoding::Gz,
                PrecompressedEncoding::Zst,
            ],
            range: true,
            conditional: true,
            router: None,
            server_name: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Strategy for resolving URLs to static files and PHP scripts.
pub enum ServeMode {
    /// Serve matching static files or `.php` files under `public_root`, and
    /// route every other path to [`ResolverConfig::entry`] (`public/index.php`).
    FrontController,
    /// Execute only `.php` scripts that exist on disk under `public_root`
    /// (with trailing `PATH_INFO` support) and return `404` for missing paths.
    ScriptFile,
    /// Emulate PHP's built-in development server (`php -S`).
    ///
    /// Resolves the longest existing prefix of the request path, looks up
    /// `index.php` then `index.html` inside directories, passes remaining
    /// segments as `PATH_INFO`, runs any `.php` file, and serves everything else
    /// as a static file without requiring a front controller. When
    /// [`ResolverConfig::router`] is set, the router runs first for every
    /// request. Hidden-file, precompressed, range, and conditional settings are
    /// ignored in this mode.
    ///
    /// Combined with [`SymlinkPolicy::Allow`], symlinks inside `public_root`
    /// are followed even when they point outside `public_root`, and one named
    /// `.php` runs the file it leads to, whatever its name (matching
    /// `php -S`); `..` segments in request paths still never escape. Not
    /// intended for production.
    DevelopmentServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Policy for path segments that start with `.` (such as `/.env` or `/.git`).
pub enum HiddenFiles {
    /// Reject with `403 Forbidden` any request that names a hidden path segment,
    /// or that leads to a file or folder with a hidden segment in its path
    /// inside `public_root`. A link to the [`ResolverConfig::entry`] script runs
    /// it, wherever the script is, and a link may lead through a folder whose
    /// name starts with `..`, as those in a mounted Kubernetes volume do.
    Deny,
    /// Allow hidden path segments inside `public_root`.
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Policy for symbolic links encountered while resolving static files and scripts.
pub enum SymlinkPolicy {
    /// Reject any path that traverses a symbolic link.
    Deny,
    /// Follow symbolic links only when their resolved target stays inside `public_root`.
    DenyEscape,
    /// Allow symbolic links accepted by the path check; in
    /// [`ServeMode::DevelopmentServer`], links pointing outside `public_root`
    /// are followed too.
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Precompressed static file encoding negotiated via `Accept-Encoding`.
///
/// When enabled in [`ResolverConfig::precompressed`], a request for `/app.css`
/// serves `/app.css.br`, `/app.css.gz`, or `/app.css.zst` when that sibling
/// file exists on disk and the client accepts the encoding.
pub enum PrecompressedEncoding {
    /// Brotli (`.br` sibling, `Content-Encoding: br`).
    Br,
    /// Gzip (`.gz` sibling, `Content-Encoding: gzip`).
    Gz,
    /// Zstandard (`.zst` sibling, `Content-Encoding: zstd`).
    Zst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Validated settings for the fixed pool of PHP worker processes.
///
/// Each PHP worker handles one request at a time in a fresh PHP request state,
/// like PHP-FPM (`pm = static`). Construct through [`PoolConfig::builder`].
pub struct PoolConfig {
    workers: WorkerCount,
    queue: NonZeroU32,
    max_requests: NonZeroU32,
    idle_timeout: Option<Duration>,
    worker_memory: Option<WorkerMemoryPolicy>,
    request_timeout: Duration,
    startup_timeout: Duration,
    shutdown_grace: Duration,
    restart: RestartPolicy,
    process_model: ProcessModel,
}

impl PoolConfig {
    /// Starts building a [`PoolConfig`] for the given [`WorkerCount`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroU32;
    /// use std::time::Duration;
    /// use ripht_host::{PoolConfig, RestartPolicy, WorkerCount};
    ///
    /// let workers = NonZeroU32::new(4).expect("nonzero");
    /// let config = PoolConfig::builder(WorkerCount::Fixed(workers))
    ///     .queue(NonZeroU32::new(64).expect("nonzero"))
    ///     .max_requests(NonZeroU32::new(500).expect("nonzero"))
    ///     .request_timeout(Duration::from_secs(30))
    ///     .restart(RestartPolicy::OnCrash)
    ///     .build()?;
    ///
    /// assert_eq!(config.request_timeout(), Duration::from_secs(30));
    /// # Ok::<(), ripht_host::PoolConfigError>(())
    /// ```
    pub fn builder(workers: WorkerCount) -> PoolConfigBuilder {
        PoolConfigBuilder::new(workers)
    }

    /// Enables recycling workers that remain idle for at least `idle_timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`PoolConfigError::InvalidIdleTimeout`] if `idle_timeout` is zero.
    pub fn recycle_idle_after(mut self, idle_timeout: Duration) -> Result<Self, PoolConfigError> {
        if idle_timeout.is_zero() {
            return Err(PoolConfigError::InvalidIdleTimeout);
        }

        self.idle_timeout = Some(idle_timeout);

        Ok(self)
    }

    /// Returns how many worker slots the pool runs.
    pub fn workers(&self) -> WorkerCount {
        self.workers
    }

    /// Returns how many requests may wait when all workers are busy before
    /// new requests receive `503 Service Unavailable`.
    pub fn queue(&self) -> NonZeroU32 {
        self.queue
    }

    /// Returns how many requests one worker serves before it is recycled.
    pub fn max_requests(&self) -> NonZeroU32 {
        self.max_requests
    }

    /// Returns the idle-recycle duration, if enabled.
    pub fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
    }

    /// Returns the soft RSS memory limit policy for workers, if enabled.
    pub fn worker_memory(&self) -> Option<WorkerMemoryPolicy> {
        self.worker_memory
    }

    /// Returns the end-to-end request timeout.
    ///
    /// A request still running past this limit is stopped, its worker is
    /// replaced, and the HTTP host answers `504 Gateway Timeout` if no headers
    /// were sent yet (or closes an already-open SSE stream).
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Returns how long the host waits for a new worker process to complete
    /// its startup handshake.
    pub fn startup_timeout(&self) -> Duration {
        self.startup_timeout
    }

    /// Returns how long the host waits for a stopping worker to exit cleanly
    /// before terminating it forcefully.
    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace
    }

    /// Returns whether exited workers are automatically restarted.
    pub fn restart(&self) -> RestartPolicy {
        self.restart
    }

    /// Returns how worker processes are started ([`ProcessModel::Fork`] or [`ProcessModel::Exec`]).
    pub fn process_model(&self) -> ProcessModel {
        self.process_model
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Builder for [`PoolConfig`].
///
/// Only the worker count is required. Every other setting has a production
/// default:
///
/// | Setting | Default |
/// |---|---|
/// | `queue` | `64` waiting requests (full queue returns `503`) |
/// | `max_requests` | `500` requests per worker before recycling |
/// | `idle_timeout` | off |
/// | `worker_memory` | off |
/// | `request_timeout` | `30s` (returns `504` before headers, cuts open streams) |
/// | `startup_timeout` | `10s` |
/// | `shutdown_grace` | `10s` |
/// | `restart` | [`RestartPolicy::OnCrash`] |
/// | `process_model` | [`ProcessModel::Fork`] on Unix, [`ProcessModel::Exec`] on Windows |
pub struct PoolConfigBuilder {
    workers: WorkerCount,
    queue: NonZeroU32,
    max_requests: NonZeroU32,
    idle_timeout: Option<Duration>,
    worker_memory: Option<WorkerMemoryPolicy>,
    request_timeout: Duration,
    startup_timeout: Duration,
    shutdown_grace: Duration,
    restart: RestartPolicy,
    process_model: ProcessModel,
}

impl PoolConfigBuilder {
    fn new(workers: WorkerCount) -> Self {
        Self {
            workers,
            queue: NonZeroU32::new(64).expect("default queue capacity"),
            max_requests: NonZeroU32::new(500).expect("default request budget"),
            idle_timeout: None,
            worker_memory: None,
            request_timeout: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(10),
            shutdown_grace: Duration::from_secs(10),
            restart: RestartPolicy::OnCrash,
            process_model: ProcessModel::default(),
        }
    }

    /// Sets how many requests may queue when all workers are busy (default `64`).
    ///
    /// Once the queue is full, additional dynamic requests fail immediately
    /// with `503 Service Unavailable`.
    pub fn queue(mut self, queue: NonZeroU32) -> Self {
        self.queue = queue;
        self
    }

    /// Sets how many requests one worker serves before being replaced with a
    /// fresh worker (default `500`), matching PHP-FPM's `pm.max_requests`.
    pub fn max_requests(mut self, max_requests: NonZeroU32) -> Self {
        self.max_requests = max_requests;
        self
    }

    /// Recycles a worker if it sits idle for `idle_timeout` (off by default).
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = Some(idle_timeout);
        self
    }

    /// Enables soft RSS memory monitoring for workers (off by default).
    pub fn worker_memory(mut self, worker_memory: WorkerMemoryPolicy) -> Self {
        self.worker_memory = Some(worker_memory);
        self
    }

    /// Sets the maximum time a single PHP request may run (default `30s`),
    /// matching PHP-FPM's `request_terminate_timeout`.
    ///
    /// When the timer expires, the host stops the worker and replaces it. The
    /// client receives `504 Gateway Timeout` if headers have not been sent yet,
    /// or the stream closes if an SSE response is already open.
    pub fn request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Sets how long a worker has to start up and complete its handshake (default `10s`).
    pub fn startup_timeout(mut self, startup_timeout: Duration) -> Self {
        self.startup_timeout = startup_timeout;
        self
    }

    /// Sets how long the host waits for a stopping worker to exit cleanly
    /// before killing it (default `10s`).
    pub fn shutdown_grace(mut self, shutdown_grace: Duration) -> Self {
        self.shutdown_grace = shutdown_grace;
        self
    }

    /// Sets when exited workers are automatically restarted (default [`RestartPolicy::OnCrash`]).
    pub fn restart(mut self, restart: RestartPolicy) -> Self {
        self.restart = restart;
        self
    }

    /// Sets whether workers fork from a shared PHP template or spawn fresh
    /// processes (default [`ProcessModel::Fork`] on Unix, [`ProcessModel::Exec`] on Windows).
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.process_model = process_model;
        self
    }

    /// Validates all settings and returns a [`PoolConfig`].
    ///
    /// # Errors
    ///
    /// - [`PoolConfigError::RequestTimeoutRequired`] — `request_timeout` is zero.
    /// - [`PoolConfigError::StartupTimeoutRequired`] — `startup_timeout` is zero.
    /// - [`PoolConfigError::InvalidIdleTimeout`] — `idle_timeout` was set to zero.
    /// - [`PoolConfigError::ForkUnsupported`] — [`ProcessModel::Fork`] was selected on Windows.
    pub fn build(self) -> Result<PoolConfig, PoolConfigError> {
        if self.request_timeout.is_zero() {
            return Err(PoolConfigError::RequestTimeoutRequired);
        }

        if self.startup_timeout.is_zero() {
            return Err(PoolConfigError::StartupTimeoutRequired);
        }

        if self.idle_timeout.is_some_and(|timeout| timeout.is_zero()) {
            return Err(PoolConfigError::InvalidIdleTimeout);
        }

        if cfg!(not(unix)) && self.process_model == ProcessModel::Fork {
            return Err(PoolConfigError::ForkUnsupported);
        }

        Ok(PoolConfig {
            workers: self.workers,
            queue: self.queue,
            max_requests: self.max_requests,
            idle_timeout: self.idle_timeout,
            worker_memory: self.worker_memory,
            request_timeout: self.request_timeout,
            startup_timeout: self.startup_timeout,
            shutdown_grace: self.shutdown_grace,
            restart: self.restart,
            process_model: self.process_model,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Error returned by [`PoolConfigBuilder::build`] or [`PoolConfig::recycle_idle_after`].
#[non_exhaustive]
pub enum PoolConfigError {
    /// `idle_timeout` was set to zero.
    InvalidIdleTimeout,
    /// `request_timeout` was set to zero.
    RequestTimeoutRequired,
    /// `startup_timeout` was set to zero.
    StartupTimeoutRequired,
    /// [`ProcessModel::Fork`] was requested on a platform that does not support `fork` (Windows).
    ForkUnsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Soft resident-memory (RSS) limit for recycling leaky PHP workers.
///
/// The host samples each worker's RSS at [`Self::sample_interval`]. When a
/// worker meets or exceeds [`Self::rss_limit_bytes`]:
///
/// - If it is idle, the host recycles it immediately.
/// - If it is running a request, the host lets the request finish and recycles
///   the worker afterward (never killing an in-flight request).
/// - If the same slot hits the memory limit three consecutive times without
///   returning a healthy sample, the pool retires the slot instead of
///   recycling in a loop.
///
/// # Examples
///
/// ```
/// use std::num::NonZeroU64;
/// use std::time::Duration;
/// use ripht_host::WorkerMemoryPolicy;
///
/// let limit = NonZeroU64::new(256 * 1024 * 1024).expect("256 MiB");
/// let policy = WorkerMemoryPolicy::new(limit, Duration::from_secs(5))?;
/// assert_eq!(policy.rss_limit_bytes(), limit);
/// # Ok::<(), ripht_host::WorkerMemoryPolicyError>(())
/// ```
pub struct WorkerMemoryPolicy {
    rss_limit_bytes: NonZeroU64,
    sample_interval: Duration,
}

impl WorkerMemoryPolicy {
    /// Creates a soft worker memory limit checked every `sample_interval`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerMemoryPolicyError::SampleIntervalRequired`] if
    /// `sample_interval` is zero.
    pub fn new(
        rss_limit_bytes: NonZeroU64,
        sample_interval: Duration,
    ) -> Result<Self, WorkerMemoryPolicyError> {
        if sample_interval.is_zero() {
            return Err(WorkerMemoryPolicyError::SampleIntervalRequired);
        }

        Ok(Self {
            rss_limit_bytes,
            sample_interval,
        })
    }

    /// Returns the resident memory ceiling in bytes.
    pub fn rss_limit_bytes(self) -> NonZeroU64 {
        self.rss_limit_bytes
    }

    /// Returns how often worker memory is sampled.
    pub fn sample_interval(self) -> Duration {
        self.sample_interval
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Error returned by [`WorkerMemoryPolicy::new`].
#[non_exhaustive]
pub enum WorkerMemoryPolicyError {
    /// `sample_interval` was set to zero.
    SampleIntervalRequired,
}

impl std::fmt::Display for WorkerMemoryPolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("worker memory sample interval must be greater than zero")
    }
}

impl std::error::Error for WorkerMemoryPolicyError {}

impl std::fmt::Display for PoolConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidIdleTimeout => "idle timeout must be greater than zero",
            Self::RequestTimeoutRequired => "request timeout must be greater than zero",
            Self::StartupTimeoutRequired => "startup timeout must be greater than zero",
            Self::ForkUnsupported => "forked workers need Unix; use ProcessModel::Exec",
        };

        formatter.write_str(message)
    }
}

impl std::error::Error for PoolConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Number of PHP worker processes to run in the pool.
pub enum WorkerCount {
    /// Size the pool automatically (determined when the pool starts, e.g., from
    /// the supplied command list or CPU parallelism).
    Auto,
    /// Run an exact, fixed number of PHP worker processes (like PHP-FPM `pm = static`).
    Fixed(NonZeroU32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// How the pool launches PHP worker processes.
pub enum ProcessModel {
    /// Start one template process per distinct worker command, initialize PHP
    /// once, and `fork` every worker from it.
    ///
    /// All forked workers share one OPcache memory segment and any preloaded
    /// classes, so recycled or replacement workers start warm. Available on
    /// macOS and Linux only.
    Fork,
    /// Spawn a separate OS process for every worker, each initializing its own
    /// PHP instance and OPcache. Supported on all platforms including Windows.
    Exec,
}

/// Defaults to [`ProcessModel::Fork`] on Unix and [`ProcessModel::Exec`] on Windows.
impl Default for ProcessModel {
    fn default() -> Self {
        if cfg!(unix) { Self::Fork } else { Self::Exec }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Whether the pool spawns a replacement when a worker process exits.
pub enum RestartPolicy {
    /// Never spawn a replacement after a worker exits.
    Never,
    /// Spawn a replacement only after an unexpected crash (such as a fatal
    /// signal, segfault, or non-zero exit). Intentional recycles still restart.
    OnCrash,
    /// Spawn a replacement after both clean exits and crashes (except slots
    /// retired by the memory circuit breaker).
    Always,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_defaults_produce_a_documented_policy() {
        let config = PoolConfig::builder(WorkerCount::Auto)
            .build()
            .expect("default pool config");

        assert_eq!(config.workers(), WorkerCount::Auto);
        assert_eq!(config.queue(), NonZeroU32::new(64).expect("queue"));
        assert_eq!(config.max_requests(), NonZeroU32::new(500).expect("budget"));
        assert_eq!(config.idle_timeout(), None);
        assert_eq!(config.worker_memory(), None);
        assert_eq!(config.request_timeout(), Duration::from_secs(30));
        assert_eq!(config.startup_timeout(), Duration::from_secs(10));
        assert_eq!(config.shutdown_grace(), Duration::from_secs(10));
        assert_eq!(
            config.process_model(),
            if cfg!(unix) {
                ProcessModel::Fork
            } else {
                ProcessModel::Exec
            }
        );
        assert_eq!(config.restart(), RestartPolicy::OnCrash);
    }

    #[test]
    fn builder_setters_override_every_field() {
        let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::MIN)
            .idle_timeout(Duration::from_secs(5))
            .worker_memory(
                WorkerMemoryPolicy::new(
                    NonZeroU64::new(4096).expect("rss limit"),
                    Duration::from_secs(1),
                )
                .expect("memory policy"),
            )
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(2))
            .shutdown_grace(Duration::from_secs(3))
            .restart(RestartPolicy::Never)
            .build()
            .expect("pool config");

        assert_eq!(config.workers(), WorkerCount::Fixed(NonZeroU32::MIN));
        assert_eq!(config.queue(), NonZeroU32::MIN);
        assert_eq!(config.max_requests(), NonZeroU32::MIN);
        assert_eq!(config.idle_timeout(), Some(Duration::from_secs(5)));
        assert_eq!(
            config.worker_memory(),
            Some(
                WorkerMemoryPolicy::new(
                    NonZeroU64::new(4096).expect("rss limit"),
                    Duration::from_secs(1),
                )
                .expect("memory policy")
            )
        );
        assert_eq!(config.request_timeout(), Duration::from_secs(1));
        assert_eq!(config.startup_timeout(), Duration::from_secs(2));
        assert_eq!(config.shutdown_grace(), Duration::from_secs(3));
        assert_eq!(config.restart(), RestartPolicy::Never);
    }

    #[test]
    fn builder_rejects_zero_lifecycle_intervals() {
        assert_eq!(
            PoolConfig::builder(WorkerCount::Auto)
                .request_timeout(Duration::ZERO)
                .build(),
            Err(PoolConfigError::RequestTimeoutRequired)
        );
        assert_eq!(
            PoolConfig::builder(WorkerCount::Auto)
                .startup_timeout(Duration::ZERO)
                .build(),
            Err(PoolConfigError::StartupTimeoutRequired)
        );
        assert_eq!(
            PoolConfig::builder(WorkerCount::Auto)
                .idle_timeout(Duration::ZERO)
                .build(),
            Err(PoolConfigError::InvalidIdleTimeout)
        );
        assert_eq!(
            WorkerMemoryPolicy::new(NonZeroU64::MIN, Duration::ZERO),
            Err(WorkerMemoryPolicyError::SampleIntervalRequired)
        );
    }

    #[test]
    fn idle_recycling_still_validates_after_construction() {
        let config = PoolConfig::builder(WorkerCount::Auto)
            .build()
            .expect("pool config");

        assert_eq!(
            config.clone().recycle_idle_after(Duration::ZERO),
            Err(PoolConfigError::InvalidIdleTimeout)
        );
        assert_eq!(
            config
                .recycle_idle_after(Duration::from_secs(5))
                .expect("idle recycling")
                .idle_timeout(),
            Some(Duration::from_secs(5))
        );
    }
}
