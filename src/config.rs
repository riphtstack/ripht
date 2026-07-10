use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub project_root: PathBuf,
    pub resolver: ResolverConfig,
    pub pool: PoolConfig,
    pub proxy: ProxyConfig,
    pub identity: HostIdentity,
    pub worker_metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolverConfig {
    pub public_root: PathBuf,
    pub entry: PathBuf,
    pub mode: ServeMode,
    pub index: Vec<String>,
    pub try_files: Vec<String>,
    pub hidden_files: HiddenFiles,
    pub symlinks: SymlinkPolicy,
    pub precompressed: Vec<PrecompressedEncoding>,
    pub range: bool,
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
pub enum ServeMode {
    FrontController,
    ScriptFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HiddenFiles {
    Deny,
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymlinkPolicy {
    Deny,
    DenyEscape,
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrecompressedEncoding {
    Br,
    Gz,
    Zst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    pub workers: WorkerCount,
    pub queue: u32,
    pub max_requests: u32,
    pub idle_timeout: Duration,
    pub request_timeout: Duration,
    pub shutdown_grace: Duration,
    pub restart: RestartPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerCount {
    Auto,
    Fixed(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    OnCrash,
    Always,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    pub trusted_proxies: Vec<TrustedProxyNet>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustedProxyNet {
    pub network: IpAddr,
    pub prefix: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentity {
    pub server_software: String,
    pub status_path: Option<String>,
    pub worker_environment: String,
    pub worker_token: String,
}
