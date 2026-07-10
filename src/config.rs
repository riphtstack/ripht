use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
/// Policy used to resolve an HTTP request to a static file or PHP script.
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
                "/index.php".to_string(),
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
    /// Permit symbolic links accepted by the path boundary.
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
    request_timeout: Duration,
    startup_timeout: Duration,
    shutdown_grace: Duration,
    restart: RestartPolicy,
}

impl PoolConfig {
    /// Creates a pool policy with no idle recycling.
    pub fn new(
        workers: WorkerCount,
        queue: NonZeroU32,
        max_requests: NonZeroU32,
        request_timeout: Duration,
        startup_timeout: Duration,
        shutdown_grace: Duration,
        restart: RestartPolicy,
    ) -> Result<Self, PoolConfigError> {
        if request_timeout.is_zero() {
            return Err(PoolConfigError::RequestTimeoutRequired);
        }

        if startup_timeout.is_zero() {
            return Err(PoolConfigError::StartupTimeoutRequired);
        }

        Ok(Self {
            workers,
            queue,
            max_requests,
            idle_timeout: None,
            request_timeout,
            startup_timeout,
            shutdown_grace,
            restart,
        })
    }

    /// Enables worker recycling after a nonzero idle interval.
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Result<Self, PoolConfigError> {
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing a pool policy.
pub enum PoolConfigError {
    /// The requested idle timeout is zero.
    InvalidIdleTimeout,
    /// The request timeout is zero.
    RequestTimeoutRequired,
    /// The worker startup timeout is zero.
    StartupTimeoutRequired,
}

impl std::fmt::Display for PoolConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidIdleTimeout => "idle timeout must be greater than zero",
            Self::RequestTimeoutRequired => "request timeout must be greater than zero",
            Self::StartupTimeoutRequired => "startup timeout must be greater than zero",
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
/// Policy for restarting an exited worker.
pub enum RestartPolicy {
    /// Never restart after process exit.
    Never,
    /// Restart only after an unexpected exit.
    OnCrash,
    /// Restart after clean and unexpected exits.
    Always,
}
