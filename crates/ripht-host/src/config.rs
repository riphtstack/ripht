//! Validated serving and worker-pool policy.
//!
//! [`ResolverConfig`] describes static/PHP request-resolution policy consumed
//! by `ServeResolver`. [`PoolConfig`], built through [`PoolConfigBuilder`],
//! is the validated fixed-worker-pool policy consumed by `WorkerPool`.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

/// Policy used to resolve an HTTP request to a static file or PHP script.
///
/// [`Default`] produces the conventional front-controller layout:
///
/// | Field | Default |
/// |---|---|
/// | `public_root` | `public` |
/// | `entry` | `public/index.php` |
/// | `mode` | [`ServeMode::FrontController`] |
/// | `index` | `index.php`, `index.html` |
/// | `try_files` | `{path}`, `{path}/`, `{entry}` |
/// | `hidden_files` | [`HiddenFiles::Deny`] |
/// | `symlinks` | [`SymlinkPolicy::DenyEscape`] |
/// | `precompressed` | [`Br`](PrecompressedEncoding::Br), [`Gz`](PrecompressedEncoding::Gz), [`Zst`](PrecompressedEncoding::Zst) |
/// | `range` | `true` |
/// | `conditional` | `true` |
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolverConfig {
    /// Public directory relative to the project root.
    pub public_root: PathBuf,
    /// Front-controller script relative to the project root.
    pub entry: PathBuf,
    /// PHP script resolution mode.
    pub mode: ServeMode,
    /// Directory index candidates in preference order.
    pub index: Vec<String>,
    /// Request-path candidates in preference order.
    pub try_files: Vec<String>,
    /// Hidden-file access policy.
    pub hidden_files: HiddenFiles,
    /// Symbolic-link access policy.
    pub symlinks: SymlinkPolicy,
    /// Precompressed representations in server preference order.
    pub precompressed: Vec<PrecompressedEncoding>,
    /// Whether byte-range requests are enabled.
    pub range: bool,
    /// Whether conditional requests are enabled.
    pub conditional: bool,
    /// php's development-server router, run first for every request in
    /// [`ServeMode::DevelopmentServer`]: relative to the project root or
    /// absolute, and free to lie outside the public root.
    pub router: Option<PathBuf>,
    /// The host php's development server names as `SERVER_NAME` in
    /// [`ServeMode::DevelopmentServer`]: the `-S` host as given, whatever the
    /// request's `Host`.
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
/// PHP script resolution strategy.
pub enum ServeMode {
    /// Route unresolved paths to one front-controller script.
    FrontController,
    /// Execute the PHP script named by the request path.
    ScriptFile,
    /// Resolve as php's development server (`php -S`) does: the longest
    /// existing prefix of the path, a directory's `index.php` then
    /// `index.html`, the rest as `PATH_INFO`; a `.php` file in any case runs,
    /// anything else is static, and nothing needs a front controller. A
    /// configured [`router`](ResolverConfig::router) runs first. The hidden-file,
    /// precompressed, range and conditional settings do not apply.
    ///
    /// With [`SymlinkPolicy::Allow`], a link inside the public root is
    /// followed wherever it leads, out of the root included, as `php -S`
    /// follows it; `..` in a request still never leaves the root. Not for
    /// production.
    DevelopmentServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Hidden-file access policy.
pub enum HiddenFiles {
    /// Reject request paths containing a hidden component.
    Deny,
    /// Permit hidden path components inside the public boundary.
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Symbolic-link access policy.
pub enum SymlinkPolicy {
    /// Reject all symbolic links.
    Deny,
    /// Permit links that remain inside the public boundary.
    DenyEscape,
    /// Permit symbolic links accepted by the path boundary; under
    /// [`ServeMode::DevelopmentServer`], links that leave it too.
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Supported precompressed representation.
pub enum PrecompressedEncoding {
    /// Brotli representation.
    Br,
    /// Gzip representation.
    Gz,
    /// Zstandard representation.
    Zst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Validated fixed-worker-pool policy.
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
    /// Starts a pool-policy builder for the given worker-count policy.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroU32;
    /// use std::time::Duration;
    /// use ripht_host::{PoolConfig, RestartPolicy, WorkerCount};
    ///
    /// let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
    ///     .queue(NonZeroU32::new(32).unwrap())
    ///     .request_timeout(Duration::from_secs(10))
    ///     .restart(RestartPolicy::OnCrash)
    ///     .build()?;
    ///
    /// assert_eq!(config.request_timeout(), Duration::from_secs(10));
    /// # Ok::<(), ripht_host::PoolConfigError>(())
    /// ```
    pub fn builder(workers: WorkerCount) -> PoolConfigBuilder {
        PoolConfigBuilder::new(workers)
    }

    /// Enables worker recycling after a nonzero idle interval.
    ///
    /// # Errors
    ///
    /// - [`PoolConfigError::InvalidIdleTimeout`] — `idle_timeout` is zero.
    pub fn recycle_idle_after(mut self, idle_timeout: Duration) -> Result<Self, PoolConfigError> {
        if idle_timeout.is_zero() {
            return Err(PoolConfigError::InvalidIdleTimeout);
        }

        self.idle_timeout = Some(idle_timeout);

        Ok(self)
    }

    /// Returns the configured worker-count policy.
    pub fn workers(&self) -> WorkerCount {
        self.workers
    }

    /// Returns the bounded admission queue capacity.
    pub fn queue(&self) -> NonZeroU32 {
        self.queue
    }

    /// Returns the maximum requests served by one worker generation.
    pub fn max_requests(&self) -> NonZeroU32 {
        self.max_requests
    }

    /// Returns the optional idle recycle interval.
    pub fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
    }

    /// Returns the optional direct-worker RSS supervision policy.
    pub fn worker_memory(&self) -> Option<WorkerMemoryPolicy> {
        self.worker_memory
    }

    /// Returns the end-to-end request timeout.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Returns the worker handshake timeout.
    pub fn startup_timeout(&self) -> Duration {
        self.startup_timeout
    }

    /// Returns the grace period used to stop a worker process.
    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace
    }

    /// Returns the unexpected-exit restart policy.
    pub fn restart(&self) -> RestartPolicy {
        self.restart
    }

    /// Returns how worker processes start.
    pub fn process_model(&self) -> ProcessModel {
        self.process_model
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Builder for [`PoolConfig`] with validated construction.
///
/// The worker-count policy is the only required input. Every other field
/// starts from an explicit default: queue capacity 64, 500 requests per
/// worker generation, no idle recycling, no worker-memory supervision, a
/// 30-second request timeout, a 10-second startup timeout, a 10-second
/// shutdown grace period, [`RestartPolicy::OnCrash`], and
/// [`ProcessModel::default`].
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

    /// Sets the bounded admission queue capacity.
    pub fn queue(mut self, queue: NonZeroU32) -> Self {
        self.queue = queue;
        self
    }

    /// Sets the maximum requests served by one worker generation.
    pub fn max_requests(mut self, max_requests: NonZeroU32) -> Self {
        self.max_requests = max_requests;
        self
    }

    /// Enables worker recycling after a nonzero idle interval.
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = Some(idle_timeout);
        self
    }

    /// Enables direct-worker RSS supervision with the supplied policy.
    pub fn worker_memory(mut self, worker_memory: WorkerMemoryPolicy) -> Self {
        self.worker_memory = Some(worker_memory);
        self
    }

    /// Sets the end-to-end request timeout.
    pub fn request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Sets the worker handshake timeout.
    pub fn startup_timeout(mut self, startup_timeout: Duration) -> Self {
        self.startup_timeout = startup_timeout;
        self
    }

    /// Sets the grace period used to stop a worker process.
    pub fn shutdown_grace(mut self, shutdown_grace: Duration) -> Self {
        self.shutdown_grace = shutdown_grace;
        self
    }

    /// Sets the unexpected-exit restart policy.
    pub fn restart(mut self, restart: RestartPolicy) -> Self {
        self.restart = restart;
        self
    }

    /// Sets how worker processes start.
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.process_model = process_model;
        self
    }

    /// Validates the accumulated policy and produces a [`PoolConfig`].
    ///
    /// # Errors
    ///
    /// - [`PoolConfigError::RequestTimeoutRequired`] — the request timeout is zero.
    /// - [`PoolConfigError::StartupTimeoutRequired`] — the startup timeout is zero.
    /// - [`PoolConfigError::InvalidIdleTimeout`] — an idle timeout was set to zero.
    /// - [`PoolConfigError::ForkUnsupported`] — [`ProcessModel::Fork`] off Unix.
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
/// Refusal returned while constructing a pool policy.
#[non_exhaustive]
pub enum PoolConfigError {
    /// The requested idle timeout is zero.
    InvalidIdleTimeout,
    /// The request timeout is zero.
    RequestTimeoutRequired,
    /// The worker startup timeout is zero.
    StartupTimeoutRequired,
    /// [`ProcessModel::Fork`] was requested where processes cannot fork.
    ForkUnsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Validated direct-worker RSS supervision policy.
pub struct WorkerMemoryPolicy {
    rss_limit_bytes: NonZeroU64,
    sample_interval: Duration,
}

impl WorkerMemoryPolicy {
    /// Creates a policy that samples the direct worker process RSS.
    ///
    /// The policy is soft: a worker at or above the limit while serving a
    /// request is recycled only after the request reaches `RequestDone`.
    ///
    /// # Errors
    ///
    /// - [`WorkerMemoryPolicyError::SampleIntervalRequired`] — the interval
    ///   is zero.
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

    /// Returns the direct-worker RSS limit in bytes.
    pub fn rss_limit_bytes(self) -> NonZeroU64 {
        self.rss_limit_bytes
    }

    /// Returns the sampling interval.
    pub fn sample_interval(self) -> Duration {
        self.sample_interval
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing a worker-memory policy.
#[non_exhaustive]
pub enum WorkerMemoryPolicyError {
    /// The sampling interval is zero.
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
/// Configured worker-count policy.
pub enum WorkerCount {
    /// Resolve the worker count from available parallelism.
    Auto,
    /// Run exactly the specified nonzero number of workers.
    Fixed(NonZeroU32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// How a pool starts its worker processes.
pub enum ProcessModel {
    /// One template process per worker command starts PHP once and forks
    /// every worker from it. Workers share OPcache's shared memory and what PHP
    /// built at startup, so a replacement worker starts warm. Unix only.
    Fork,
    /// Every worker is a new process that starts PHP itself.
    Exec,
}

/// [`ProcessModel::Fork`] on Unix, [`ProcessModel::Exec`] elsewhere.
impl Default for ProcessModel {
    fn default() -> Self {
        if cfg!(unix) { Self::Fork } else { Self::Exec }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Policy for restarting an exited worker.
pub enum RestartPolicy {
    /// Never restart after process exit.
    Never,
    /// Restart only after an unexpected exit.
    OnCrash,
    /// Restart after clean and unexpected exits.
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
