use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
/// Complete configuration for an HTTP host instance.
pub struct ServerConfig {
    /// Address on which the host accepts connections.
    pub listen: SocketAddr,
    /// Application root used to resolve host-relative paths.
    pub project_root: PathBuf,
    /// Request resolution policy.
    pub resolver: ResolverConfig,
    /// Worker-pool policy.
    pub pool: PoolConfig,
    /// Reverse-proxy trust policy.
    pub proxy: ProxyConfig,
    /// Host and worker process identity.
    pub identity: HostIdentity,
    /// Application-defined metadata sent to workers.
    pub worker_metadata: BTreeMap<String, String>,
}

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

#[derive(Clone, Debug, PartialEq, Eq)]
/// Reverse-proxy trust configuration.
pub struct ProxyConfig {
    /// Networks authorized to provide forwarded client identity.
    pub trusted_proxies: Vec<TrustedProxyNet>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Validated IP network trusted as a reverse proxy.
pub struct TrustedProxyNet {
    network: IpAddr,
    prefix: u8,
}

impl TrustedProxyNet {
    /// Creates a network after validating its address-family prefix.
    pub fn new(network: IpAddr, prefix: u8) -> Result<Self, TrustedProxyNetError> {
        let max_prefix = if network.is_ipv4() { 32 } else { 128 };

        if prefix > max_prefix {
            return Err(TrustedProxyNetError::InvalidPrefix);
        }

        Ok(Self { network, prefix })
    }

    /// Returns the network address.
    pub fn network(&self) -> IpAddr {
        self.network
    }

    /// Returns the CIDR prefix length.
    pub fn prefix(&self) -> u8 {
        self.prefix
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing a trusted proxy network.
pub enum TrustedProxyNetError {
    /// The prefix is too large for the address family.
    InvalidPrefix,
}

impl std::fmt::Display for TrustedProxyNetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("trusted proxy prefix does not match the IP address family")
    }
}

impl std::error::Error for TrustedProxyNetError {}

#[derive(Clone, PartialEq, Eq)]
/// Process identity and private worker-launch credentials.
pub struct HostIdentity {
    server_software: String,
    status_path: Option<String>,
    worker_environment: String,
    worker_token: String,
}

impl HostIdentity {
    /// Creates a host identity with a nonempty worker launch credential.
    pub fn new(
        server_software: String,
        status_path: Option<String>,
        worker_environment: String,
        worker_token: String,
    ) -> Result<Self, HostIdentityError> {
        if server_software.trim().is_empty() {
            return Err(HostIdentityError::ServerSoftwareRequired);
        }

        if status_path
            .as_deref()
            .is_some_and(|path| !path.starts_with('/') || path.starts_with("//"))
        {
            return Err(HostIdentityError::InvalidStatusPath);
        }

        if worker_environment.trim().is_empty() {
            return Err(HostIdentityError::WorkerEnvironmentRequired);
        }

        if worker_token.is_empty() {
            return Err(HostIdentityError::WorkerTokenRequired);
        }

        Ok(Self {
            server_software,
            status_path,
            worker_environment,
            worker_token,
        })
    }

    /// Returns the value reported as the HTTP server software.
    pub fn server_software(&self) -> &str {
        &self.server_software
    }

    /// Returns the optional host status endpoint.
    pub fn status_path(&self) -> Option<&str> {
        self.status_path.as_deref()
    }

    /// Returns the environment variable used to select worker mode.
    pub fn worker_environment(&self) -> &str {
        &self.worker_environment
    }

    /// Returns the private value authenticating a worker-mode launch.
    pub fn worker_token(&self) -> &str {
        &self.worker_token
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Refusal returned while constructing host process identity.
pub enum HostIdentityError {
    /// HTTP server software identity is empty.
    ServerSoftwareRequired,
    /// The status endpoint is not an absolute origin path.
    InvalidStatusPath,
    /// Worker-mode environment variable name is empty.
    WorkerEnvironmentRequired,
    /// Worker launch credential is empty.
    WorkerTokenRequired,
}

impl std::fmt::Display for HostIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::ServerSoftwareRequired => "server software identity is required",
            Self::InvalidStatusPath => "status path must be one absolute origin path",
            Self::WorkerEnvironmentRequired => "worker environment variable is required",
            Self::WorkerTokenRequired => "worker launch token is required",
        };

        formatter.write_str(message)
    }
}

impl std::error::Error for HostIdentityError {}

impl std::fmt::Debug for HostIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostIdentity")
            .field("server_software", &self.server_software)
            .field("status_path", &self.status_path)
            .field("worker_environment", &self.worker_environment)
            .field("worker_token", &"[REDACTED]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_identity_requires_private_worker_launch_values() {
        let result = HostIdentity::new(
            "ripht".to_string(),
            Some("/_status".to_string()),
            "RIPHT_WORKER".to_string(),
            String::new(),
        );

        assert_eq!(result, Err(HostIdentityError::WorkerTokenRequired));
    }

    #[test]
    fn host_identity_debug_redacts_worker_token() {
        let identity = HostIdentity::new(
            "ripht".to_string(),
            None,
            "RIPHT_WORKER".to_string(),
            "secret".to_string(),
        )
        .expect("host identity");
        let debug = format!("{identity:?}");

        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("secret"));
    }
}
