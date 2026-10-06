//! Deterministic reconstruction of reviewed Static PHP CLI executables.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as CapOpenOptionsExt;
use cap_std::fs::{Dir, MetadataExt as CapMetadataExt, OpenOptions};
use cap_std::io_lifetimes::AsFilelike;
use flate2::read::MultiGzDecoder;
use processkit::{Command, JobRunner, OutputBufferPolicy, ProcessResult, ProcessRunner};
use ripht_runtime_manifest::ProviderPin;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::directory_sync::open_syncable_directory;
use crate::{ReviewedStaticPhpCliProvider, StaticPhpCliProvider};

const MAX_MICRO_EXECUTABLE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TOOL_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PROVIDER_CACHE_ENTRIES: usize = 4_096;
const MAX_PROVIDER_QUARANTINE_ENTRIES: usize = 4;
const MAX_QUARANTINE_NAME_ATTEMPTS: usize = 1_024;
const MICRO_ARCHIVE_MEMBER: &str = "micro.sfx";
const OUTPUT_BUFFER_LINES: usize = 512;
/// Names cache entries unique within the process; it moves with the process-facts row.
static CACHE_ENTRY_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct ValidatedTool {
    executable: Arc<StagedToolExecutable>,
}

impl std::fmt::Debug for ValidatedTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidatedTool")
            .field("tool", &self.executable.tool)
            .field("source_path", &self.executable.source_path)
            .field("sha256", &self.executable.sha256)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ValidatedTool {
    fn eq(&self, other: &Self) -> bool {
        self.executable.source_path == other.executable.source_path
            && self.executable.sha256 == other.executable.sha256
    }
}

impl Eq for ValidatedTool {}

impl ValidatedTool {
    fn execution_path(&self) -> Result<PathBuf, StaticPhpCliBootstrapError> {
        self.executable.execution_path()
    }

    fn lookup_directory(&self) -> Result<&Path, StaticPhpCliBootstrapError> {
        validate_open_tool(&self.executable)?;
        self.executable
            .path
            .parent()
            .ok_or_else(|| StaticPhpCliBootstrapError::ToolChanged {
                tool: self.executable.tool,
                path: self.executable.path.clone(),
            })
    }

    fn validate(&self) -> Result<(), StaticPhpCliBootstrapError> {
        validate_open_tool(&self.executable)
    }
}

struct StagedToolExecutable {
    directory: Option<tempfile::TempDir>,
    source_path: PathBuf,
    path: PathBuf,
    file: File,
    sha256: String,
    tool: &'static str,
}

impl StagedToolExecutable {
    #[cfg(target_os = "linux")]
    fn execution_path(&self) -> Result<PathBuf, StaticPhpCliBootstrapError> {
        validate_open_tool(self)?;
        use std::os::fd::AsRawFd;

        let path = Path::new("/proc/self/fd").join(self.file.as_raw_fd().to_string());
        let descriptor =
            File::open(&path).map_err(|source| StaticPhpCliBootstrapError::ToolUnavailable {
                tool: self.tool,
                path: path.clone(),
                source,
            })?;
        let descriptor_identity = file_identity(&descriptor).map_err(|source| {
            StaticPhpCliBootstrapError::ToolUnavailable {
                tool: self.tool,
                path: path.clone(),
                source,
            }
        })?;
        let retained_identity = file_identity(&self.file).map_err(|source| {
            StaticPhpCliBootstrapError::ToolUnavailable {
                tool: self.tool,
                path: self.path.clone(),
                source,
            }
        })?;
        if descriptor_identity != retained_identity {
            return Err(StaticPhpCliBootstrapError::ToolChanged {
                tool: self.tool,
                path,
            });
        }
        Ok(path)
    }

    #[cfg(target_os = "macos")]
    fn execution_path(&self) -> Result<PathBuf, StaticPhpCliBootstrapError> {
        validate_open_tool(self)?;
        Ok(self.path.clone())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn execution_path(&self) -> Result<PathBuf, StaticPhpCliBootstrapError> {
        Err(StaticPhpCliBootstrapError::ToolExecutionUnsupported {
            operating_system: std::env::consts::OS,
        })
    }
}

impl Drop for StagedToolExecutable {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(directory) = &self.directory {
            use std::os::unix::fs::PermissionsExt;

            let _ = fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700));
        }

        if let Some(directory) = self.directory.take() {
            let _ = directory.close();
        }
    }
}

/// Exact local executables used to reconstruct a reviewed provider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliBootstrapTools {
    git: ValidatedTool,
    patch: ValidatedTool,
    composer: ValidatedTool,
    php: ValidatedTool,
}

impl StaticPhpCliBootstrapTools {
    /// Validates and content-binds every construction tool.
    ///
    /// # Errors
    ///
    /// Returns an error when a path is relative, missing, not a regular file,
    /// or not executable.
    pub fn new(
        git: impl AsRef<Path>,
        patch: impl AsRef<Path>,
        composer: impl AsRef<Path>,
        php: impl AsRef<Path>,
    ) -> Result<Self, StaticPhpCliBootstrapError> {
        Ok(Self {
            git: validate_tool("git", git.as_ref())?,
            patch: validate_tool("patch", patch.as_ref())?,
            composer: validate_tool("composer", composer.as_ref())?,
            php: validate_tool("php", php.as_ref())?,
        })
    }
}

/// Exact local executables used to acquire and reconstruct a reviewed provider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewedProviderAcquisitionTools {
    bootstrap: StaticPhpCliBootstrapTools,
    git_remote_https: ValidatedTool,
    curl: ValidatedTool,
}

impl ReviewedProviderAcquisitionTools {
    /// Validates and content-binds every acquisition and construction tool.
    pub fn new(
        git: impl AsRef<Path>,
        git_remote_https: impl AsRef<Path>,
        patch: impl AsRef<Path>,
        composer: impl AsRef<Path>,
        php: impl AsRef<Path>,
        curl: impl AsRef<Path>,
    ) -> Result<Self, StaticPhpCliBootstrapError> {
        Ok(Self {
            bootstrap: StaticPhpCliBootstrapTools::new(git, patch, composer, php)?,
            git_remote_https: validate_tool("git-remote-https", git_remote_https.as_ref())?,
            curl: validate_tool("curl", curl.as_ref())?,
        })
    }

    /// Returns the validated local construction tools.
    pub fn bootstrap_tools(&self) -> &StaticPhpCliBootstrapTools {
        &self.bootstrap
    }
}

/// A directory that caches exact reviewed provider executables.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewedProviderCache {
    root: PathBuf,
}

impl ReviewedProviderCache {
    /// Creates or opens a cache root without accepting a symbolic-link root.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StaticPhpCliBootstrapError> {
        let root = absolute_path(root.as_ref())?;
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(StaticPhpCliBootstrapError::InvalidProviderCache { path: root });
            }
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&root).map_err(|source| {
                    io_error("create reviewed provider cache", Some(&root), source)
                })?;
            }
            Err(source) => {
                return Err(io_error(
                    "inspect reviewed provider cache",
                    Some(&root),
                    source,
                ));
            }
        }
        let metadata = fs::symlink_metadata(&root)
            .map_err(|source| io_error("inspect reviewed provider cache", Some(&root), source))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(StaticPhpCliBootstrapError::InvalidProviderCache { path: root });
        }
        let root = fs::canonicalize(&root)
            .map_err(|source| io_error("resolve reviewed provider cache", Some(&root), source))?;
        Ok(Self { root })
    }

    /// Returns the canonical cache root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path reserved for one exact provider executable digest.
    pub fn provider_path(&self, reviewed: &ReviewedStaticPhpCliProvider) -> PathBuf {
        self.root
            .join(format!("provider-{}", reviewed.pin().executable_sha256()))
    }
}

/// Caller-owned local inputs for one reviewed provider reconstruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliBootstrapInputs {
    source_repository: PathBuf,
    micro_archive: PathBuf,
    output: PathBuf,
}

impl StaticPhpCliBootstrapInputs {
    /// Captures local construction inputs and the output destination.
    ///
    /// # Errors
    ///
    /// Returns an error when an input is missing, has the wrong file type, or
    /// the output has no file name.
    pub fn new(
        source_repository: impl AsRef<Path>,
        micro_archive: impl AsRef<Path>,
        output: impl AsRef<Path>,
    ) -> Result<Self, StaticPhpCliBootstrapError> {
        let source_repository = canonical_input(
            "source repository",
            source_repository.as_ref(),
            InputKind::Directory,
        )?;
        let micro_archive =
            canonical_input("micro archive", micro_archive.as_ref(), InputKind::File)?;
        let output = absolute_path(output.as_ref())?;
        if output.file_name().is_none() {
            return Err(StaticPhpCliBootstrapError::InvalidOutputPath { path: output });
        }
        Ok(Self {
            source_repository,
            micro_archive,
            output,
        })
    }

    /// Returns the reviewed source repository supplied by the caller.
    pub fn source_repository(&self) -> &Path {
        &self.source_repository
    }

    /// Returns the exact caller-supplied micro archive.
    pub fn micro_archive(&self) -> &Path {
        &self.micro_archive
    }

    /// Returns the destination for the reviewed executable.
    pub fn output(&self) -> &Path {
        &self.output
    }
}

/// Deadlines, cleanup, output, and cancellation policy for one reconstruction.
#[derive(Clone, Debug)]
pub struct StaticPhpCliBootstrapExecution {
    command_timeout: Duration,
    overall_timeout: Duration,
    shutdown_grace: Duration,
    output_limit_bytes: usize,
    cancellation: Option<StaticPhpCliBootstrapCancellation>,
}

/// Cancellation authority for one reviewed provider reconstruction.
#[derive(Clone, Debug, Default)]
pub struct StaticPhpCliBootstrapCancellation {
    inner: processkit::CancellationToken,
}

impl StaticPhpCliBootstrapCancellation {
    /// Cancels the active command tree and prevents later commands from starting.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

impl StaticPhpCliBootstrapExecution {
    /// Creates a bounded execution policy.
    ///
    /// # Errors
    ///
    /// Returns an error for inconsistent deadlines or a zero output limit.
    pub fn new(
        command_timeout: Duration,
        overall_timeout: Duration,
        shutdown_grace: Duration,
        output_limit_bytes: usize,
    ) -> Result<Self, StaticPhpCliBootstrapError> {
        validate_timeout(command_timeout)?;
        validate_timeout(overall_timeout)?;
        if command_timeout > overall_timeout
            || shutdown_grace.is_zero()
            || Instant::now().checked_add(shutdown_grace).is_none()
            || output_limit_bytes == 0
        {
            return Err(StaticPhpCliBootstrapError::InvalidExecutionPolicy {
                command_timeout,
                overall_timeout,
                shutdown_grace,
                output_limit_bytes,
            });
        }
        Ok(Self {
            command_timeout,
            overall_timeout,
            shutdown_grace,
            output_limit_bytes,
            cancellation: None,
        })
    }

    /// Cancels the active command and its descendants when `cancellation` fires.
    #[must_use]
    pub fn cancel_on(mut self, cancellation: StaticPhpCliBootstrapCancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the maximum duration of one command.
    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    /// Returns the monotonic budget checked across construction and publication.
    ///
    /// Destination cleanup and rollback still complete after expiry so a timeout
    /// cannot leave a partial publication selected.
    pub fn overall_timeout(&self) -> Duration {
        self.overall_timeout
    }

    /// Returns the TERM-to-KILL grace for command trees.
    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace
    }

    /// Returns the retained output limit.
    pub fn output_limit_bytes(&self) -> usize {
        self.output_limit_bytes
    }
}

/// Whether construction may replace an existing destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderExecutablePublication {
    /// Create a new destination and refuse an existing path.
    Create,
    /// Replace one existing regular destination with rollback protection.
    Replace,
}

/// How a reviewed provider executable became available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderExecutableDisposition {
    /// A new destination was published.
    Created,
    /// An existing reviewed executable was validated without rebuilding it.
    Reused,
    /// An existing destination was explicitly replaced.
    Replaced,
}

/// One published and digest-validated reviewed provider executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliBootstrapOutput {
    path: PathBuf,
    pin: ProviderPin,
    disposition: ProviderExecutableDisposition,
}

impl StaticPhpCliBootstrapOutput {
    /// Returns the published executable path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the reviewed provider identity proven at publication.
    pub fn pin(&self) -> &ProviderPin {
        &self.pin
    }

    /// Returns whether construction created, reused, or replaced the output.
    pub fn disposition(&self) -> ProviderExecutableDisposition {
        self.disposition
    }

    /// Opens the executable through Ripht's pinned provider boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if the executable no longer matches the reviewed pin.
    pub fn open_provider(&self) -> Result<StaticPhpCliProvider, crate::ProviderExecutableError> {
        StaticPhpCliProvider::open(&self.path, self.pin.clone())
    }
}

/// Reconstructs and atomically publishes one catalog-reviewed provider executable.
///
/// Acquisition stays with the caller. Use the reviewed catalog's source and
/// micro URLs to acquire the two local inputs before calling this function.
///
/// # Errors
///
/// Returns a typed error for invalid inputs, command failure, timeout,
/// cancellation, digest mismatch, unsafe archive shape, or publication failure.
pub async fn bootstrap_reviewed_static_php_cli_provider(
    reviewed: &ReviewedStaticPhpCliProvider,
    tools: &StaticPhpCliBootstrapTools,
    inputs: &StaticPhpCliBootstrapInputs,
    execution: &StaticPhpCliBootstrapExecution,
    publication: ProviderExecutablePublication,
) -> Result<StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapError> {
    let contract = BootstrapContract::from_reviewed(reviewed);
    bootstrap(
        &contract,
        reviewed.pin(),
        &JobRunner::new(),
        tools,
        inputs,
        execution,
        publication,
    )
    .await
}

/// Validates and reuses a reviewed provider without rebuilding it.
///
/// # Errors
///
/// Returns an error when the output is missing, unsafe, or has the wrong digest.
pub fn reuse_reviewed_static_php_cli_provider(
    reviewed: &ReviewedStaticPhpCliProvider,
    output: impl AsRef<Path>,
) -> Result<StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapError> {
    let output = absolute_path(output.as_ref())?;
    let output = canonical_output_path(&output)?;
    validate_published_output(&output, reviewed.pin().executable_sha256())?;
    Ok(StaticPhpCliBootstrapOutput {
        path: output,
        pin: reviewed.pin().clone(),
        disposition: ProviderExecutableDisposition::Reused,
    })
}

/// Acquires, reconstructs, and caches one catalog-reviewed provider executable.
///
/// A valid digest-keyed cache entry performs no network work. Invalid entries and staging
/// directories left by interrupted acquisitions are moved to unique quarantine names while the
/// provider-specific cache lock is held.
///
/// # Errors
///
/// Returns a typed error for an unsafe cache, concurrent acquisition, command failure, timeout,
/// cancellation, digest mismatch, or failed atomic publication.
pub async fn acquire_reviewed_static_php_cli_provider(
    reviewed: &ReviewedStaticPhpCliProvider,
    cache: &ReviewedProviderCache,
    tools: &ReviewedProviderAcquisitionTools,
    execution: &StaticPhpCliBootstrapExecution,
) -> Result<StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapError> {
    validate_reviewed_acquisition_urls(reviewed)?;
    let deadline = Instant::now()
        .checked_add(execution.overall_timeout)
        .ok_or_else(|| execution_policy_error(execution))?;
    let budget = OperationBudget {
        deadline,
        timeout: execution.overall_timeout,
    };
    let bound = bind_provider_cache(cache, reviewed, &budget)?;
    recover_interrupted_acquisitions(&bound, reviewed, &budget)?;

    let output = cache.provider_path(reviewed);
    match bound.directory.symlink_metadata(
        output
            .file_name()
            .expect("provider cache output always has a file name"),
    ) {
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(io_error(
                "inspect cached reviewed provider",
                Some(&output),
                source,
            ));
        }
        Ok(metadata) if metadata.is_file() && !metadata.is_symlink() => {
            match reuse_reviewed_static_php_cli_provider(reviewed, &output) {
                Ok(output) => return Ok(output),
                Err(_) => quarantine_cache_entry(&bound, output.file_name().unwrap(), &budget)?,
            }
        }
        Ok(_) => quarantine_cache_entry(&bound, output.file_name().unwrap(), &budget)?,
    }

    let stage_prefix = acquisition_stage_prefix(reviewed);
    let staging = tempfile::Builder::new()
        .prefix(&stage_prefix)
        .tempdir_in(&bound.path)
        .map_err(|source| {
            io_error(
                "create reviewed provider acquisition directory",
                Some(&bound.path),
                source,
            )
        })?;
    revalidate_provider_cache(&bound)?;
    let source = staging.path().join("source");
    let micro_archive = staging.path().join("micro.tar.gz");
    acquire_reviewed_source(reviewed, tools, execution, deadline, &source).await?;
    acquire_reviewed_micro(
        reviewed,
        tools,
        execution,
        deadline,
        &micro_archive,
        &budget,
    )
    .await?;
    revalidate_provider_cache(&bound)?;

    let remaining = remaining_execution(execution, deadline)?;
    let inputs = StaticPhpCliBootstrapInputs::new(&source, &micro_archive, &output)?;
    let built = bootstrap_reviewed_static_php_cli_provider(
        reviewed,
        tools.bootstrap_tools(),
        &inputs,
        &remaining,
        ProviderExecutablePublication::Create,
    )
    .await?;
    revalidate_provider_cache(&bound)?;
    Ok(built)
}

struct BoundProviderCache {
    path: PathBuf,
    directory: Dir,
    identity: FileIdentity,
    quarantine_prefix: String,
    _lock: File,
    lock_identity: FileIdentity,
    lock_name: OsString,
}

fn bind_provider_cache(
    cache: &ReviewedProviderCache,
    reviewed: &ReviewedStaticPhpCliProvider,
    budget: &OperationBudget,
) -> Result<BoundProviderCache, StaticPhpCliBootstrapError> {
    budget.check()?;
    let metadata = fs::symlink_metadata(&cache.root)
        .map_err(|source| io_error("inspect reviewed provider cache", Some(&cache.root), source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(StaticPhpCliBootstrapError::InvalidProviderCache {
            path: cache.root.clone(),
        });
    }
    let directory = Dir::open_ambient_dir(&cache.root, ambient_authority())
        .map_err(|source| io_error("open reviewed provider cache", Some(&cache.root), source))?;
    let identity = file_identity(&directory.as_filelike_view::<File>())
        .map_err(|source| io_error("inspect reviewed provider cache", Some(&cache.root), source))?;
    sync_directory(&directory, &cache.root)?;
    let lock_name = OsString::from(format!(
        ".provider-{}.acquire.lock",
        reviewed.pin().executable_sha256()
    ));
    let quarantine_prefix = format!(".quarantine-{}-", reviewed.pin().executable_sha256());
    let lock =
        acquire_publication_lock(&directory, &cache.root, &lock_name, budget).map_err(|error| {
            match error {
                StaticPhpCliBootstrapError::PublicationBusy { path } => {
                    StaticPhpCliBootstrapError::AcquisitionBusy { path }
                }
                error => error,
            }
        })?;
    let lock_identity = file_identity(&lock).map_err(|source| {
        io_error(
            "inspect reviewed provider acquisition lock",
            Some(&cache.root.join(&lock_name)),
            source,
        )
    })?;
    Ok(BoundProviderCache {
        path: cache.root.clone(),
        directory,
        identity,
        quarantine_prefix,
        _lock: lock,
        lock_identity,
        lock_name,
    })
}

fn revalidate_provider_cache(cache: &BoundProviderCache) -> Result<(), StaticPhpCliBootstrapError> {
    let current = open_syncable_directory(&cache.path)
        .and_then(|file| file_identity(&file))
        .map_err(|source| {
            io_error(
                "revalidate reviewed provider cache",
                Some(&cache.path),
                source,
            )
        })?;
    if current != cache.identity {
        return Err(StaticPhpCliBootstrapError::ProviderCacheReplaced {
            path: cache.path.clone(),
        });
    }
    let lock_path = cache.path.join(&cache.lock_name);
    let lock = open_regular_single_link(&cache.directory, Path::new(&cache.lock_name))?;
    let lock_identity = file_identity(&lock).map_err(|source| {
        io_error(
            "revalidate reviewed provider acquisition lock",
            Some(&lock_path),
            source,
        )
    })?;
    if lock_identity != cache.lock_identity {
        return Err(StaticPhpCliBootstrapError::AcquisitionLockReplaced { path: lock_path });
    }
    Ok(())
}

fn acquisition_stage_prefix(reviewed: &ReviewedStaticPhpCliProvider) -> String {
    format!(".acquire-{}-", reviewed.pin().executable_sha256())
}

fn recover_interrupted_acquisitions(
    cache: &BoundProviderCache,
    reviewed: &ReviewedStaticPhpCliProvider,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    let prefix = acquisition_stage_prefix(reviewed);
    let mut names = read_cache_names(cache, budget)?;
    names.sort();
    for name in names {
        if name.to_string_lossy().starts_with(&prefix) {
            quarantine_cache_entry(cache, &name, budget)?;
        }
    }
    retire_quarantine_entries(cache, budget)
}

fn quarantine_cache_entry(
    cache: &BoundProviderCache,
    name: &OsStr,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    revalidate_provider_cache(cache)?;
    let mut quarantine = None;
    for _ in 0..MAX_QUARANTINE_NAME_ATTEMPTS {
        budget.check()?;
        let generation = CACHE_ENTRY_GENERATION.fetch_add(1, Ordering::Relaxed);
        let candidate = OsString::from(format!(
            "{}{}-{generation}",
            cache.quarantine_prefix,
            std::process::id()
        ));
        match cache.directory.symlink_metadata(&candidate) {
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                quarantine = Some(candidate);
                break;
            }
            Ok(_) => continue,
            Err(source) => {
                return Err(io_error(
                    "inspect reviewed provider quarantine name",
                    Some(&cache.path.join(&candidate)),
                    source,
                ));
            }
        }
    }
    let quarantine = quarantine.ok_or_else(|| StaticPhpCliBootstrapError::QuarantineNameLimit {
        path: cache.path.clone(),
        attempts: MAX_QUARANTINE_NAME_ATTEMPTS,
    })?;
    cache.directory.create_dir(&quarantine).map_err(|source| {
        io_error(
            "create reviewed provider quarantine directory",
            Some(&cache.path.join(&quarantine)),
            source,
        )
    })?;
    let quarantine_directory =
        cache
            .directory
            .open_dir_nofollow(&quarantine)
            .map_err(|source| {
                io_error(
                    "bind reviewed provider quarantine directory",
                    Some(&cache.path.join(&quarantine)),
                    source,
                )
            })?;
    #[cfg(unix)]
    quarantine_directory
        .as_filelike_view::<File>()
        .set_permissions({
            use std::os::unix::fs::PermissionsExt;

            fs::Permissions::from_mode(0o700)
        })
        .map_err(|source| {
            io_error(
                "protect reviewed provider quarantine directory",
                Some(&cache.path.join(&quarantine)),
                source,
            )
        })?;
    if let Err(source) = cache.directory.rename(name, &quarantine_directory, "entry") {
        let _ = quarantine_directory.remove_open_dir_all();
        return Err(io_error(
            "quarantine reviewed provider cache entry",
            Some(&cache.path.join(name)),
            source,
        ));
    }
    sync_directory(&quarantine_directory, &cache.path.join(&quarantine))?;
    sync_directory(&cache.directory, &cache.path)?;
    revalidate_provider_cache(cache)?;
    retire_quarantine_entries(cache, budget)
}

fn retire_quarantine_entries(
    cache: &BoundProviderCache,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    revalidate_provider_cache(cache)?;
    let mut names = read_cache_names(cache, budget)?
        .into_iter()
        .filter(|name| name.to_string_lossy().starts_with(&cache.quarantine_prefix))
        .collect::<Vec<_>>();
    names.sort();
    let mut remaining = names.len();
    for name in names {
        if remaining <= MAX_PROVIDER_QUARANTINE_ENTRIES {
            break;
        }
        if retire_quarantine_entry_with(cache, &name, budget, || {})? {
            remaining -= 1;
        }
    }
    revalidate_provider_cache(cache)
}

fn read_cache_names(
    cache: &BoundProviderCache,
    budget: &OperationBudget,
) -> Result<Vec<OsString>, StaticPhpCliBootstrapError> {
    let mut names = Vec::new();
    let entries = cache
        .directory
        .entries()
        .map_err(|source| io_error("read reviewed provider cache", Some(&cache.path), source))?;
    for entry in entries {
        budget.check()?;
        if names.len() == MAX_PROVIDER_CACHE_ENTRIES {
            return Err(StaticPhpCliBootstrapError::ProviderCacheEntryLimit {
                path: cache.path.clone(),
                limit: MAX_PROVIDER_CACHE_ENTRIES,
            });
        }
        names.push(
            entry
                .map_err(|source| {
                    io_error(
                        "read reviewed provider cache entry",
                        Some(&cache.path),
                        source,
                    )
                })?
                .file_name(),
        );
    }
    Ok(names)
}

fn retire_quarantine_entry_with<F>(
    cache: &BoundProviderCache,
    name: &OsStr,
    budget: &OperationBudget,
    before_remove: F,
) -> Result<bool, StaticPhpCliBootstrapError>
where
    F: FnOnce(),
{
    budget.check()?;
    revalidate_provider_cache(cache)?;
    let path = cache.path.join(name);
    let before = match cache.directory.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(source) => {
            return Err(io_error(
                "inspect reviewed provider quarantine entry",
                Some(&path),
                source,
            ));
        }
    };
    let identity = FileIdentity {
        device: before.dev(),
        inode: before.ino(),
    };
    let directory = if before.is_dir() && !before.is_symlink() {
        let directory = cache.directory.open_dir_nofollow(name).map_err(|source| {
            io_error(
                "bind reviewed provider quarantine directory",
                Some(&path),
                source,
            )
        })?;
        let opened = file_identity(&directory.as_filelike_view::<File>()).map_err(|source| {
            io_error(
                "inspect reviewed provider quarantine directory",
                Some(&path),
                source,
            )
        })?;
        if opened != identity {
            return Ok(false);
        }
        directory
    } else {
        return Ok(false);
    };

    before_remove();
    budget.check()?;
    revalidate_provider_cache(cache)?;
    let current = match cache.directory.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(source) => {
            return Err(io_error(
                "reinspect reviewed provider quarantine entry",
                Some(&path),
                source,
            ));
        }
    };
    let current_identity = FileIdentity {
        device: current.dev(),
        inode: current.ino(),
    };
    if current_identity != identity
        || current.is_dir() != before.is_dir()
        || current.is_symlink() != before.is_symlink()
    {
        return Ok(false);
    }

    directory.remove_open_dir_all().map_err(|source| {
        io_error(
            "retire reviewed provider quarantine directory",
            Some(&path),
            source,
        )
    })?;
    sync_directory(&cache.directory, &cache.path)?;
    revalidate_provider_cache(cache)?;
    Ok(true)
}

async fn acquire_reviewed_source(
    reviewed: &ReviewedStaticPhpCliProvider,
    tools: &ReviewedProviderAcquisitionTools,
    execution: &StaticPhpCliBootstrapExecution,
    deadline: Instant,
    destination: &Path,
) -> Result<(), StaticPhpCliBootstrapError> {
    let runner = JobRunner::new();
    let _ = run_bound_command(
        &runner,
        Command::new(tools.bootstrap.git.execution_path()?)
            .args(["init", "--quiet"])
            .arg(destination),
        "initialize reviewed provider source",
        execution,
        deadline,
        &[&tools.bootstrap.git],
    )
    .await?;
    let git_helper_directory = tools.git_remote_https.lookup_directory()?.to_path_buf();
    let _ = run_bound_command(
        &runner,
        Command::new(tools.bootstrap.git.execution_path()?)
            .env("GIT_EXEC_PATH", &git_helper_directory)
            .arg("-C")
            .arg(destination)
            .args([
                "-c",
                "protocol.file.allow=never",
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
            ])
            .arg(reviewed.source_repository())
            .arg(reviewed.source_commit()),
        "fetch reviewed provider commit",
        execution,
        deadline,
        &[&tools.bootstrap.git, &tools.git_remote_https],
    )
    .await?;
    let _ = run_bound_command(
        &runner,
        Command::new(tools.bootstrap.git.execution_path()?)
            .arg("-C")
            .arg(destination)
            .args(["checkout", "--quiet", "--detach", "FETCH_HEAD"]),
        "check out acquired provider commit",
        execution,
        deadline,
        &[&tools.bootstrap.git],
    )
    .await?;
    let head = run_bound_command(
        &runner,
        Command::new(tools.bootstrap.git.execution_path()?)
            .arg("-C")
            .arg(destination)
            .args(["rev-parse", "HEAD"]),
        "verify acquired provider commit",
        execution,
        deadline,
        &[&tools.bootstrap.git],
    )
    .await?;
    let found = head.stdout().trim();
    if found != reviewed.source_commit() {
        return Err(StaticPhpCliBootstrapError::SourceCommitMismatch {
            expected: reviewed.source_commit().to_string(),
            found: found.to_string(),
        });
    }
    Ok(())
}

async fn acquire_reviewed_micro(
    reviewed: &ReviewedStaticPhpCliProvider,
    tools: &ReviewedProviderAcquisitionTools,
    execution: &StaticPhpCliBootstrapExecution,
    deadline: Instant,
    destination: &Path,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    let _ = run_bound_command(
        &JobRunner::new(),
        Command::new(tools.curl.execution_path()?)
            .args([
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                "--silent",
                "--show-error",
                "--max-filesize",
                "268435456",
                "--output",
            ])
            .arg(destination)
            .arg("--")
            .arg(reviewed.micro_url()),
        "download reviewed micro archive",
        execution,
        deadline,
        &[&tools.curl],
    )
    .await?;
    validate_file_digest_with_budget(
        "micro archive",
        destination,
        reviewed.micro_archive_sha256(),
        budget,
    )
}

fn validate_reviewed_acquisition_urls(
    reviewed: &ReviewedStaticPhpCliProvider,
) -> Result<(), StaticPhpCliBootstrapError> {
    for (input, value) in [
        ("provider source repository", reviewed.source_repository()),
        ("provider micro archive", reviewed.micro_url()),
    ] {
        if !value.starts_with("https://") {
            return Err(StaticPhpCliBootstrapError::UnsafeAcquisitionUrl {
                input,
                value: value.to_string(),
            });
        }
    }
    Ok(())
}

fn remaining_execution(
    execution: &StaticPhpCliBootstrapExecution,
    deadline: Instant,
) -> Result<StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(StaticPhpCliBootstrapError::OverallTimeout {
            timeout: execution.overall_timeout,
        });
    }
    let mut remaining_execution = StaticPhpCliBootstrapExecution::new(
        execution.command_timeout.min(remaining),
        remaining,
        execution.shutdown_grace,
        execution.output_limit_bytes,
    )?;
    remaining_execution
        .cancellation
        .clone_from(&execution.cancellation);
    Ok(remaining_execution)
}

#[derive(Clone, Copy)]
struct BootstrapContract<'a> {
    source_commit: &'a str,
    composer_lock_sha256: &'a str,
    patch_sha256: &'a str,
    patch: &'static [u8],
    phar_sha256: &'a str,
    micro_archive_sha256: &'a str,
    micro_sha256: &'a str,
    executable_sha256: &'a str,
}

impl<'a> BootstrapContract<'a> {
    fn from_reviewed(reviewed: &'a ReviewedStaticPhpCliProvider) -> Self {
        Self {
            source_commit: reviewed.source_commit(),
            composer_lock_sha256: reviewed.composer_lock_sha256(),
            patch_sha256: reviewed.patch_sha256(),
            patch: reviewed.patch_bytes(),
            phar_sha256: reviewed.phar_sha256(),
            micro_archive_sha256: reviewed.micro_archive_sha256(),
            micro_sha256: reviewed.micro_sha256(),
            executable_sha256: reviewed.pin().executable_sha256(),
        }
    }
}

async fn bootstrap(
    contract: &BootstrapContract<'_>,
    pin: &ProviderPin,
    runner: &dyn ProcessRunner,
    tools: &StaticPhpCliBootstrapTools,
    inputs: &StaticPhpCliBootstrapInputs,
    execution: &StaticPhpCliBootstrapExecution,
    publication: ProviderExecutablePublication,
) -> Result<StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapError> {
    let deadline = Instant::now()
        .checked_add(execution.overall_timeout)
        .ok_or_else(|| execution_policy_error(execution))?;
    let budget = OperationBudget {
        deadline,
        timeout: execution.overall_timeout,
    };
    budget.check()?;
    let output_parent = prepare_output(&inputs.output, publication, &budget)?;
    budget.check()?;
    validate_bytes_digest("provider patch", contract.patch, contract.patch_sha256)?;

    let temporary = tempfile::Builder::new()
        .prefix("ripht-spc-provider-")
        .tempdir()
        .map_err(|source| io_error("create provider staging directory", None, source))?;
    let source = temporary.path().join("source");
    let micro = temporary.path().join("micro");
    let staged_archive = temporary.path().join("micro.tar.gz");
    let patch = temporary.path().join("reviewed.patch");
    fs::create_dir(&micro)
        .map_err(|source| io_error("create micro staging directory", Some(&micro), source))?;
    let mut micro_input = open_bound_input(&inputs.micro_archive)?;
    stage_file(&mut micro_input, &staged_archive, &budget)?;
    validate_file_digest_with_budget(
        "micro archive",
        &staged_archive,
        contract.micro_archive_sha256,
        &budget,
    )?;
    write_durable_file(&patch, contract.patch, &budget)?;

    let commit = format!("{}^{{commit}}", contract.source_commit);
    let _ = run_bound_command(
        runner,
        Command::new(tools.git.execution_path()?)
            .arg("-C")
            .arg(&inputs.source_repository)
            .args(["cat-file", "-e"])
            .arg(&commit),
        "resolve reviewed provider commit",
        execution,
        deadline,
        &[&tools.git],
    )
    .await?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.git.execution_path()?)
            .args(["clone", "--quiet", "--no-checkout", "--no-hardlinks"])
            .arg(&inputs.source_repository)
            .arg(&source),
        "clone reviewed provider source",
        execution,
        deadline,
        &[&tools.git],
    )
    .await?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.git.execution_path()?)
            .arg("-C")
            .arg(&source)
            .args(["checkout", "--quiet", "--detach"])
            .arg(contract.source_commit),
        "check out reviewed provider commit",
        execution,
        deadline,
        &[&tools.git],
    )
    .await?;
    validate_file_digest_with_budget(
        "Composer lock",
        &source.join("composer.lock"),
        contract.composer_lock_sha256,
        &budget,
    )?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.patch.execution_path()?)
            .arg("-d")
            .arg(&source)
            .args(["-p1", "-i"])
            .arg(&patch),
        "apply reviewed provider patch",
        execution,
        deadline,
        &[&tools.patch],
    )
    .await?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.php.execution_path()?)
            .arg(tools.composer.execution_path()?)
            .current_dir(&source)
            .args([
                "install",
                "--no-interaction",
                "--no-progress",
                "--prefer-dist",
            ]),
        "install provider dependencies",
        execution,
        deadline,
        &[&tools.php, &tools.composer],
    )
    .await?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.php.execution_path()?)
            .arg(source.join("vendor/bin/phpunit"))
            .arg(source.join("tests/StaticPHP/Util/FileSystemTest.php"))
            .arg("--no-coverage"),
        "run provider license-resource proof",
        execution,
        deadline,
        &[&tools.php],
    )
    .await?;
    let _ = run_bound_command(
        runner,
        Command::new(tools.php.execution_path()?)
            .arg(source.join("vendor/bin/box"))
            .current_dir(&source)
            .args(["compile", "--sort-compiled-files"]),
        "compile provider PHAR",
        execution,
        deadline,
        &[&tools.php],
    )
    .await?;
    validate_file_digest_with_budget(
        "provider PHAR",
        &source.join("spc.phar"),
        contract.phar_sha256,
        &budget,
    )?;

    let micro_executable = micro.join(MICRO_ARCHIVE_MEMBER);
    extract_micro_archive(&staged_archive, &micro_executable, &budget)?;
    validate_file_digest_with_budget(
        "micro executable",
        &micro_executable,
        contract.micro_sha256,
        &budget,
    )?;

    // The owned directory reserves a unique name while leaving the `-O` file absent.
    let publication_stage = tempfile::Builder::new()
        .prefix(".ripht-provider-publication-")
        .tempdir_in(&output_parent.path)
        .map_err(|source| {
            io_error(
                "create provider publication directory",
                Some(&output_parent.path),
                source,
            )
        })?;
    budget.check()?;
    let pending_path = publication_stage.path().join("provider");
    let _ = run_bound_command(
        runner,
        Command::new(tools.php.execution_path()?)
            .arg(source.join("bin/spc"))
            .arg("micro:combine")
            .arg(source.join("spc.phar"))
            .args(["-M"])
            .arg(&micro_executable)
            .args(["-O"])
            .arg(&pending_path)
            .args(["-I", "memory_limit=2G"]),
        "combine provider executable",
        execution,
        deadline,
        &[&tools.php],
    )
    .await?;

    let stage_name = publication_stage
        .path()
        .file_name()
        .expect("temporary directory name");
    let stage_directory = output_parent
        .directory
        .open_dir_nofollow(stage_name)
        .map_err(|source| {
            io_error(
                "bind provider publication directory",
                Some(publication_stage.path()),
                source,
            )
        })?;
    let mut pending = open_regular_single_link(&stage_directory, Path::new("provider"))?;
    set_executable(&pending)?;
    validate_open_file_digest_with_budget(
        "provider executable",
        &mut pending,
        contract.executable_sha256,
        Some(&budget),
    )?;
    pending
        .sync_all()
        .map_err(|source| io_error("sync pending provider output", Some(&pending_path), source))?;

    let disposition = publish(
        &output_parent,
        &stage_directory,
        &mut pending,
        &inputs.output,
        publication,
        contract.executable_sha256,
        &budget,
    )?;
    let output_name = inputs
        .output
        .file_name()
        .expect("validated output file name");
    Ok(StaticPhpCliBootstrapOutput {
        path: output_parent.path.join(output_name),
        pin: pin.clone(),
        disposition,
    })
}

#[derive(Clone, Copy)]
struct OperationBudget {
    deadline: Instant,
    timeout: Duration,
}

impl OperationBudget {
    fn check(self) -> Result<(), StaticPhpCliBootstrapError> {
        if Instant::now() >= self.deadline {
            Err(StaticPhpCliBootstrapError::OverallTimeout {
                timeout: self.timeout,
            })
        } else {
            Ok(())
        }
    }
}

struct BoundDirectory {
    path: PathBuf,
    directory: Dir,
    identity: FileIdentity,
    existing_output: Option<FileIdentity>,
    _lock: File,
    lock_identity: FileIdentity,
    lock_name: OsString,
}

fn prepare_output(
    output: &Path,
    publication: ProviderExecutablePublication,
    budget: &OperationBudget,
) -> Result<BoundDirectory, StaticPhpCliBootstrapError> {
    budget.check()?;
    let parent = output
        .parent()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: output.to_path_buf(),
        })?;
    fs::create_dir_all(parent)
        .map_err(|source| io_error("create provider output directory", Some(parent), source))?;
    let path = fs::canonicalize(parent)
        .map_err(|source| io_error("resolve provider output directory", Some(parent), source))?;
    let directory = Dir::open_ambient_dir(&path, ambient_authority())
        .map_err(|source| io_error("open provider output directory", Some(&path), source))?;
    let identity = file_identity(&directory.as_filelike_view::<File>())
        .map_err(|source| io_error("inspect provider output directory", Some(&path), source))?;
    sync_directory(&directory, &path)?;

    let name = output.file_name().expect("validated output file name");
    let lock_name = publication_lock_name(name);
    let lock = acquire_publication_lock(&directory, &path, &lock_name, budget)?;
    let existing_output = match directory.symlink_metadata(name) {
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            if publication == ProviderExecutablePublication::Replace {
                return Err(StaticPhpCliBootstrapError::OutputMissing {
                    path: output.to_path_buf(),
                });
            }
            None
        }
        Err(source) => return Err(io_error("inspect provider output", Some(output), source)),
        Ok(_) if publication == ProviderExecutablePublication::Create => {
            return Err(StaticPhpCliBootstrapError::OutputAlreadyExists {
                path: output.to_path_buf(),
            });
        }
        Ok(metadata) if !metadata.is_file() || metadata.is_symlink() => {
            return Err(StaticPhpCliBootstrapError::InvalidPublishedOutput {
                path: output.to_path_buf(),
            });
        }
        Ok(_) => {
            let file = open_regular_single_link(&directory, Path::new(name))?;
            Some(
                file_identity(&file)
                    .map_err(|source| io_error("inspect provider output", Some(output), source))?,
            )
        }
    };
    budget.check()?;
    let lock_identity = file_identity(&lock)
        .map_err(|source| io_error("inspect provider publication lock", Some(&path), source))?;
    Ok(BoundDirectory {
        path,
        directory,
        identity,
        existing_output,
        _lock: lock,
        lock_identity,
        lock_name,
    })
}

fn publication_lock_name(output_name: &OsStr) -> OsString {
    let mut name = OsString::from(".");
    name.push(output_name);
    name.push(".ripht-provider.lock");
    name
}

fn acquire_publication_lock(
    directory: &Dir,
    directory_path: &Path,
    lock_name: &OsStr,
    budget: &OperationBudget,
) -> Result<File, StaticPhpCliBootstrapError> {
    let lock_path = directory_path.join(lock_name);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.mode(0o600);
    let lock = directory
        .open_with(lock_name, &options)
        .map_err(|source| io_error("open provider publication lock", Some(&lock_path), source))?
        .into_std();
    let metadata = lock.metadata().map_err(|source| {
        io_error(
            "inspect provider publication lock",
            Some(&lock_path),
            source,
        )
    })?;
    if !metadata.is_file() || link_count(&metadata) != 1 {
        return Err(StaticPhpCliBootstrapError::InvalidPublicationLock { path: lock_path });
    }

    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(StaticPhpCliBootstrapError::PublicationBusy { path: lock_path });
        }
        Err(fs::TryLockError::Error(source)) => {
            return Err(io_error(
                "lock provider publication",
                Some(&lock_path),
                source,
            ));
        }
    }
    budget.check()?;
    sync_directory(directory, directory_path)?;
    Ok(lock)
}

fn publish(
    parent: &BoundDirectory,
    stage: &Dir,
    pending: &mut File,
    output: &Path,
    publication: ProviderExecutablePublication,
    expected_digest: &str,
    budget: &OperationBudget,
) -> Result<ProviderExecutableDisposition, StaticPhpCliBootstrapError> {
    budget.check()?;
    revalidate_directory(parent)?;
    revalidate_publication_lock(parent)?;
    let name = output.file_name().expect("validated output file name");
    let identity = file_identity(pending)
        .map_err(|source| io_error("inspect pending provider output", Some(output), source))?;
    match publication {
        ProviderExecutablePublication::Create => {
            stage
                .hard_link("provider", &parent.directory, name)
                .map_err(|source| {
                    if source.kind() == std::io::ErrorKind::AlreadyExists {
                        StaticPhpCliBootstrapError::OutputAlreadyExists {
                            path: output.to_path_buf(),
                        }
                    } else {
                        io_error("publish provider output", Some(output), source)
                    }
                })?;
            if let Err(source) = stage.remove_file("provider") {
                let cause = io_error("retire pending provider link", Some(output), source);
                return cleanup_created_output(parent, name, output, identity, cause);
            }
            if let Err(error) =
                validate_publication(parent, name, pending, identity, expected_digest, budget)
            {
                return cleanup_created_output(parent, name, output, identity, error);
            }
            if let Err(error) = sync_directory(&parent.directory, &parent.path) {
                return cleanup_created_output(parent, name, output, identity, error);
            }
            if let Err(error) = revalidate_directory(parent) {
                return cleanup_created_output(parent, name, output, identity, error);
            }
            if let Err(error) = revalidate_publication_lock(parent) {
                return cleanup_created_output(parent, name, output, identity, error);
            }
            if let Err(error) = budget.check() {
                return cleanup_created_output(parent, name, output, identity, error);
            }
            Ok(ProviderExecutableDisposition::Created)
        }
        ProviderExecutablePublication::Replace => replace_output(
            parent,
            stage,
            pending,
            identity,
            output,
            expected_digest,
            budget,
        ),
    }
}

fn replace_output(
    parent: &BoundDirectory,
    stage: &Dir,
    pending: &mut File,
    pending_identity: FileIdentity,
    output: &Path,
    expected_digest: &str,
    budget: &OperationBudget,
) -> Result<ProviderExecutableDisposition, StaticPhpCliBootstrapError> {
    budget.check()?;
    revalidate_publication_lock(parent)?;
    let output_name = output.file_name().expect("validated output file name");
    let old = open_regular_single_link(&parent.directory, Path::new(output_name))?;
    let old_identity = file_identity(&old)
        .map_err(|source| io_error("inspect replaced provider output", Some(output), source))?;
    if parent.existing_output != Some(old_identity) {
        return Err(
            StaticPhpCliBootstrapError::OutputReplacedDuringPublication {
                path: output.to_path_buf(),
            },
        );
    }
    parent
        .directory
        .hard_link(output_name, stage, "backup")
        .map_err(|source| io_error("retain provider output backup", Some(output), source))?;
    let backup = open_regular_file(stage, Path::new("backup"))?;
    if file_identity(&backup)
        .map_err(|source| io_error("inspect provider output backup", Some(output), source))?
        != old_identity
    {
        let _ = stage.remove_file("backup");
        return Err(
            StaticPhpCliBootstrapError::OutputReplacedDuringPublication {
                path: output.to_path_buf(),
            },
        );
    }
    if let Err(source) = stage.rename("provider", &parent.directory, output_name) {
        let _ = stage.remove_file("backup");
        return Err(io_error("replace provider output", Some(output), source));
    }
    if let Err(error) = validate_publication(
        parent,
        output_name,
        pending,
        pending_identity,
        expected_digest,
        budget,
    ) {
        return rollback_replacement(parent, stage, output_name, output, pending_identity, error);
    }
    if let Err(error) = sync_directory(&parent.directory, &parent.path) {
        return rollback_replacement(parent, stage, output_name, output, pending_identity, error);
    }
    if let Err(error) = revalidate_directory(parent) {
        return rollback_replacement(parent, stage, output_name, output, pending_identity, error);
    }
    if let Err(error) = revalidate_publication_lock(parent) {
        return rollback_replacement(parent, stage, output_name, output, pending_identity, error);
    }
    if let Err(error) = budget.check() {
        return rollback_replacement(parent, stage, output_name, output, pending_identity, error);
    }
    if let Err(source) = stage.remove_file("backup") {
        return rollback_replacement(
            parent,
            stage,
            output_name,
            output,
            pending_identity,
            io_error("remove provider output backup", Some(output), source),
        );
    }
    Ok(ProviderExecutableDisposition::Replaced)
}

fn rollback_replacement(
    parent: &BoundDirectory,
    stage: &Dir,
    output_name: &OsStr,
    output: &Path,
    pending_identity: FileIdentity,
    cause: StaticPhpCliBootstrapError,
) -> Result<ProviderExecutableDisposition, StaticPhpCliBootstrapError> {
    if let Err(rollback) = validate_current_output_identity(parent, output_name, pending_identity) {
        return Err(StaticPhpCliBootstrapError::ReplacementRollbackFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            rollback: Box::new(rollback),
        });
    }
    if let Err(rollback) = revalidate_publication_lock(parent) {
        return Err(StaticPhpCliBootstrapError::ReplacementRollbackFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            rollback: Box::new(rollback),
        });
    }
    match stage.rename("backup", &parent.directory, output_name) {
        Ok(()) => match sync_directory(&parent.directory, &parent.path) {
            Ok(()) => Err(cause),
            Err(rollback) => Err(StaticPhpCliBootstrapError::ReplacementRollbackFailed {
                path: output.to_path_buf(),
                cause: Box::new(cause),
                rollback: Box::new(rollback),
            }),
        },
        Err(rollback) => Err(StaticPhpCliBootstrapError::ReplacementRollbackFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            rollback: Box::new(io_error(
                "restore provider output backup",
                Some(output),
                rollback,
            )),
        }),
    }
}

fn cleanup_created_output(
    parent: &BoundDirectory,
    output_name: &OsStr,
    output: &Path,
    published_identity: FileIdentity,
    cause: StaticPhpCliBootstrapError,
) -> Result<ProviderExecutableDisposition, StaticPhpCliBootstrapError> {
    if let Err(cleanup) = validate_current_output_identity(parent, output_name, published_identity)
    {
        return Err(StaticPhpCliBootstrapError::CreatedOutputCleanupFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            cleanup: Box::new(cleanup),
        });
    }
    if let Err(cleanup) = revalidate_publication_lock(parent) {
        return Err(StaticPhpCliBootstrapError::CreatedOutputCleanupFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            cleanup: Box::new(cleanup),
        });
    }
    if let Err(cleanup) = parent.directory.remove_file(output_name) {
        return Err(StaticPhpCliBootstrapError::CreatedOutputCleanupFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            cleanup: Box::new(io_error(
                "remove failed provider output",
                Some(output),
                cleanup,
            )),
        });
    }
    if let Err(cleanup) = sync_directory(&parent.directory, &parent.path) {
        return Err(StaticPhpCliBootstrapError::CreatedOutputCleanupFailed {
            path: output.to_path_buf(),
            cause: Box::new(cause),
            cleanup: Box::new(cleanup),
        });
    }
    Err(cause)
}

fn validate_publication(
    parent: &BoundDirectory,
    name: &OsStr,
    pending: &mut File,
    pending_identity: FileIdentity,
    expected_digest: &str,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    let path = parent.path.join(name);
    let mut published = open_regular_single_link(&parent.directory, Path::new(name))?;
    if file_identity(&published)
        .map_err(|source| io_error("inspect published provider output", Some(&path), source))?
        != pending_identity
    {
        return Err(StaticPhpCliBootstrapError::OutputReplacedDuringPublication { path });
    }
    validate_open_file_digest_with_budget(
        "provider executable",
        &mut published,
        expected_digest,
        Some(budget),
    )?;
    validate_open_file_digest_with_budget(
        "provider executable",
        pending,
        expected_digest,
        Some(budget),
    )?;
    published
        .sync_all()
        .map_err(|source| io_error("sync provider output", Some(&path), source))
}

fn extract_micro_archive(
    archive: &Path,
    destination: &Path,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    let archive_file = File::open(archive)
        .map_err(|source| io_error("open micro archive", Some(archive), source))?;
    let decoder = MultiGzDecoder::new(archive_file);
    let mut archive_reader = tar::Archive::new(decoder);
    archive_reader.set_ignore_zeros(true);
    let mut entries = archive_reader
        .entries()
        .map_err(|source| io_error("read micro archive", Some(archive), source))?;
    let Some(entry) = entries.next() else {
        return Err(StaticPhpCliBootstrapError::UnsafeMicroArchive);
    };
    let mut entry =
        entry.map_err(|source| io_error("read micro archive entry", Some(archive), source))?;
    let path = entry
        .path()
        .map_err(|source| io_error("read micro archive entry path", Some(archive), source))?;
    if path.as_ref() != Path::new(MICRO_ARCHIVE_MEMBER)
        || !entry.header().entry_type().is_file()
        || entry.size() > MAX_MICRO_EXECUTABLE_BYTES
    {
        return Err(StaticPhpCliBootstrapError::UnsafeMicroArchive);
    }

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut output = options
        .open(destination)
        .map_err(|source| io_error("create micro executable", Some(destination), source))?;
    let expected_size = entry.size();
    let copied = match copy_with_budget(&mut entry, &mut output, budget, MAX_MICRO_EXECUTABLE_BYTES)
    {
        Ok(copied) => copied,
        Err(error) => {
            drop(output);
            let _ = fs::remove_file(destination);
            return Err(error);
        }
    };
    if copied != expected_size {
        drop(output);
        let _ = fs::remove_file(destination);
        return Err(StaticPhpCliBootstrapError::UnsafeMicroArchive);
    }
    if let Err(source) = output.sync_all() {
        drop(output);
        let _ = fs::remove_file(destination);
        return Err(io_error("sync micro executable", Some(destination), source));
    }
    if let Err(error) = budget.check() {
        drop(output);
        let _ = fs::remove_file(destination);
        return Err(error);
    }
    if entries.next().is_some() {
        drop(output);
        let _ = fs::remove_file(destination);
        return Err(StaticPhpCliBootstrapError::UnsafeMicroArchive);
    }
    Ok(())
}

async fn run_command(
    runner: &dyn ProcessRunner,
    command: Command,
    step: &'static str,
    execution: &StaticPhpCliBootstrapExecution,
    deadline: Instant,
) -> Result<ProcessResult<String>, StaticPhpCliBootstrapError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(StaticPhpCliBootstrapError::OverallTimeout {
            timeout: execution.overall_timeout,
        });
    }
    let mut command = command
        .timeout(execution.command_timeout.min(remaining))
        .timeout_grace(execution.shutdown_grace)
        .output_buffer(
            OutputBufferPolicy::bounded(OUTPUT_BUFFER_LINES)
                .with_max_bytes(execution.output_limit_bytes),
        );
    if let Some(cancellation) = &execution.cancellation {
        command = command.cancel_on(cancellation.inner.clone());
    }
    let result = runner
        .output_string(&command)
        .await
        .map_err(|source| command_error(step, source))?;
    if result.is_success() {
        Ok(result)
    } else {
        Err(command_error(
            step,
            result
                .ensure_success()
                .expect_err("unsuccessful process result"),
        ))
    }
}

async fn run_bound_command(
    runner: &dyn ProcessRunner,
    command: Command,
    step: &'static str,
    execution: &StaticPhpCliBootstrapExecution,
    deadline: Instant,
    tools: &[&ValidatedTool],
) -> Result<ProcessResult<String>, StaticPhpCliBootstrapError> {
    for tool in tools {
        tool.validate()?;
    }
    let result = run_command(runner, command, step, execution, deadline).await;
    let validation = tools.iter().try_for_each(|tool| tool.validate());
    match (result, validation) {
        (Ok(result), Ok(())) => Ok(result),
        (_, Err(error)) | (Err(error), Ok(())) => Err(error),
    }
}

fn validate_tool(
    tool: &'static str,
    path: &Path,
) -> Result<ValidatedTool, StaticPhpCliBootstrapError> {
    if !path.is_absolute() {
        return Err(StaticPhpCliBootstrapError::ToolPathNotAbsolute {
            tool,
            path: path.to_path_buf(),
        });
    }
    let path =
        fs::canonicalize(path).map_err(|source| StaticPhpCliBootstrapError::ToolUnavailable {
            tool,
            path: path.to_path_buf(),
            source,
        })?;
    let mut source_file = open_bound_input_with_links(&path).map_err(|_| {
        StaticPhpCliBootstrapError::UnsafeToolFile {
            tool,
            path: path.clone(),
        }
    })?;
    let metadata =
        source_file
            .metadata()
            .map_err(|source| StaticPhpCliBootstrapError::ToolUnavailable {
                tool,
                path: path.clone(),
                source,
            })?;
    if !metadata.is_file() || !metadata_is_executable(&metadata) {
        return Err(StaticPhpCliBootstrapError::ToolNotExecutable { tool, path });
    }
    if metadata.len() > MAX_TOOL_EXECUTABLE_BYTES {
        return Err(StaticPhpCliBootstrapError::ToolTooLarge {
            tool,
            path,
            limit: MAX_TOOL_EXECUTABLE_BYTES,
        });
    }

    if cfg!(target_os = "macos") {
        let sha256 = digest_open_tool(&mut source_file, &path)?;
        let executable = StagedToolExecutable {
            directory: None,
            source_path: path.clone(),
            path,
            file: source_file,
            sha256,
            tool,
        };
        validate_open_tool(&executable)?;
        return Ok(ValidatedTool {
            executable: Arc::new(executable),
        });
    }

    let directory = tempfile::Builder::new()
        .prefix("ripht-bootstrap-tool-")
        .tempdir()
        .map_err(|source| io_error("create private tool staging directory", None, source))?;
    #[cfg(unix)]
    fs::set_permissions(directory.path(), {
        use std::os::unix::fs::PermissionsExt;

        fs::Permissions::from_mode(0o700)
    })
    .map_err(|source| {
        io_error(
            "protect private tool staging directory",
            Some(directory.path()),
            source,
        )
    })?;
    let staged_path = directory.path().join(tool);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o500);
    }
    let mut staged_file = options
        .open(&staged_path)
        .map_err(|source| io_error("create private staged tool", Some(&staged_path), source))?;
    let mut digest = Sha256::new();
    let mut copied = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = source_file
            .read(&mut buffer)
            .map_err(|source| io_error("read tool executable", Some(&path), source))?;
        if count == 0 {
            break;
        }
        copied = copied.saturating_add(count as u64);
        if copied > MAX_TOOL_EXECUTABLE_BYTES {
            return Err(StaticPhpCliBootstrapError::ToolTooLarge {
                tool,
                path,
                limit: MAX_TOOL_EXECUTABLE_BYTES,
            });
        }
        digest.update(&buffer[..count]);
        staged_file
            .write_all(&buffer[..count])
            .map_err(|source| io_error("write private staged tool", Some(&staged_path), source))?;
    }
    staged_file
        .sync_all()
        .map_err(|source| io_error("sync private staged tool", Some(&staged_path), source))?;
    #[cfg(unix)]
    staged_file
        .set_permissions({
            use std::os::unix::fs::PermissionsExt;

            fs::Permissions::from_mode(0o500)
        })
        .map_err(|source| io_error("protect private staged tool", Some(&staged_path), source))?;
    drop(staged_file);

    let sha256 = format!("{:x}", digest.finalize());
    validate_open_file_digest("tool source", &mut source_file, &sha256).map_err(|_| {
        StaticPhpCliBootstrapError::ToolChanged {
            tool,
            path: path.clone(),
        }
    })?;
    let file =
        open_bound_input(&staged_path).map_err(|_| StaticPhpCliBootstrapError::ToolChanged {
            tool,
            path: staged_path.clone(),
        })?;
    #[cfg(target_os = "linux")]
    make_tool_inheritable(&file).map_err(|source| {
        io_error(
            "make private staged tool inheritable",
            Some(&staged_path),
            source,
        )
    })?;
    #[cfg(unix)]
    fs::set_permissions(directory.path(), {
        use std::os::unix::fs::PermissionsExt;

        fs::Permissions::from_mode(0o500)
    })
    .map_err(|source| {
        io_error(
            "seal private tool staging directory",
            Some(directory.path()),
            source,
        )
    })?;
    let executable = StagedToolExecutable {
        directory: Some(directory),
        source_path: path,
        path: staged_path,
        file,
        sha256,
        tool,
    };
    validate_open_tool(&executable)?;
    Ok(ValidatedTool {
        executable: Arc::new(executable),
    })
}

fn digest_open_tool(file: &mut File, path: &Path) -> Result<String, StaticPhpCliBootstrapError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|source| io_error("rewind system tool", Some(path), source))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|source| io_error("read system tool", Some(path), source))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(target_os = "linux")]
fn make_tool_inheritable(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let descriptor = file.as_raw_fd();
    // SAFETY: `descriptor` belongs to the live borrowed `File`; F_GETFD does not modify memory.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the descriptor remains owned by `file`; only close-on-exec is cleared.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn validate_open_tool(tool: &StagedToolExecutable) -> Result<(), StaticPhpCliBootstrapError> {
    let metadata =
        tool.file
            .metadata()
            .map_err(|source| StaticPhpCliBootstrapError::ToolUnavailable {
                tool: tool.tool,
                path: tool.path.clone(),
                source,
            })?;
    if !metadata.is_file() || !metadata_is_executable(&metadata) || link_count(&metadata) != 1 {
        return Err(StaticPhpCliBootstrapError::ToolChanged {
            tool: tool.tool,
            path: tool.path.clone(),
        });
    }
    let current =
        open_bound_input(&tool.path).map_err(|_| StaticPhpCliBootstrapError::ToolChanged {
            tool: tool.tool,
            path: tool.path.clone(),
        })?;
    let current_identity = file_identity(&current)
        .map_err(|source| io_error("inspect private staged tool", Some(&tool.path), source))?;
    let retained_identity = file_identity(&tool.file)
        .map_err(|source| io_error("inspect retained staged tool", Some(&tool.path), source))?;
    if current_identity != retained_identity {
        return Err(StaticPhpCliBootstrapError::ToolChanged {
            tool: tool.tool,
            path: tool.path.clone(),
        });
    }
    let mut retained = tool
        .file
        .try_clone()
        .map_err(|source| io_error("clone retained staged tool", Some(&tool.path), source))?;
    validate_open_file_digest("staged tool", &mut retained, &tool.sha256).map_err(|_| {
        StaticPhpCliBootstrapError::ToolChanged {
            tool: tool.tool,
            path: tool.path.clone(),
        }
    })
}

#[derive(Clone, Copy)]
enum InputKind {
    Directory,
    File,
}

fn canonical_input(
    input: &'static str,
    path: &Path,
    kind: InputKind,
) -> Result<PathBuf, StaticPhpCliBootstrapError> {
    let path =
        fs::canonicalize(path).map_err(|source| StaticPhpCliBootstrapError::InputUnavailable {
            input,
            path: path.to_path_buf(),
            source,
        })?;
    let metadata =
        fs::metadata(&path).map_err(|source| StaticPhpCliBootstrapError::InputUnavailable {
            input,
            path: path.clone(),
            source,
        })?;
    let valid = match kind {
        InputKind::Directory => metadata.is_dir(),
        InputKind::File => metadata.is_file(),
    };
    if !valid {
        return Err(StaticPhpCliBootstrapError::InvalidInputType { input, path });
    }
    Ok(path)
}

fn absolute_path(path: &Path) -> Result<PathBuf, StaticPhpCliBootstrapError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::env::current_dir()
        .map(|directory| directory.join(path))
        .map_err(|source| io_error("resolve current directory", None, source))
}

fn canonical_output_path(path: &Path) -> Result<PathBuf, StaticPhpCliBootstrapError> {
    let name = path
        .file_name()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: path.to_path_buf(),
        })?;
    let parent = path
        .parent()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: path.to_path_buf(),
        })?;
    fs::canonicalize(parent)
        .map(|parent| parent.join(name))
        .map_err(|source| io_error("resolve provider output directory", Some(parent), source))
}

fn validate_timeout(timeout: Duration) -> Result<(), StaticPhpCliBootstrapError> {
    if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
        return Err(StaticPhpCliBootstrapError::InvalidCommandTimeout { timeout });
    }
    Ok(())
}

fn execution_policy_error(
    execution: &StaticPhpCliBootstrapExecution,
) -> StaticPhpCliBootstrapError {
    StaticPhpCliBootstrapError::InvalidExecutionPolicy {
        command_timeout: execution.command_timeout,
        overall_timeout: execution.overall_timeout,
        shutdown_grace: execution.shutdown_grace,
        output_limit_bytes: execution.output_limit_bytes,
    }
}

fn stage_file(
    source_file: &mut File,
    destination: &Path,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    let mut destination_file = File::create(destination)
        .map_err(|error| io_error("create staged construction input", Some(destination), error))?;
    copy_with_budget(source_file, &mut destination_file, budget, u64::MAX)?;
    destination_file
        .sync_all()
        .map_err(|error| io_error("sync staged construction input", Some(destination), error))?;
    budget.check()
}

fn copy_with_budget(
    source: &mut impl Read,
    destination: &mut impl Write,
    budget: &OperationBudget,
    limit: u64,
) -> Result<u64, StaticPhpCliBootstrapError> {
    let mut copied = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        budget.check()?;
        let remaining = limit.saturating_sub(copied);
        if remaining == 0 {
            let mut extra = [0_u8; 1];
            if source
                .read(&mut extra)
                .map_err(|source| io_error("read bounded construction input", None, source))?
                != 0
            {
                return Err(StaticPhpCliBootstrapError::UnsafeMicroArchive);
            }
            break;
        }
        let chunk_length = buffer.len().min(remaining as usize);
        let count = source
            .read(&mut buffer[..chunk_length])
            .map_err(|source| io_error("read construction input", None, source))?;
        if count == 0 {
            break;
        }
        destination
            .write_all(&buffer[..count])
            .map_err(|source| io_error("write construction input", None, source))?;
        copied += count as u64;
    }
    budget.check()?;
    Ok(copied)
}

fn open_bound_input(path: &Path) -> Result<File, StaticPhpCliBootstrapError> {
    open_bound_regular_file(path, true)
}

fn open_bound_input_with_links(path: &Path) -> Result<File, StaticPhpCliBootstrapError> {
    open_bound_regular_file(path, false)
}

fn open_bound_regular_file(
    path: &Path,
    require_single_link: bool,
) -> Result<File, StaticPhpCliBootstrapError> {
    let parent = path
        .parent()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: path.to_path_buf(),
        })?;
    let name = path
        .file_name()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: path.to_path_buf(),
        })?;
    let directory = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|source| io_error("open construction input directory", Some(parent), source))?;
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect construction input", Some(path), source))?;
    if !before.is_file() || before.is_symlink() || require_single_link && before.nlink() != 1 {
        return Err(StaticPhpCliBootstrapError::UnsafeConstructionInput {
            path: path.to_path_buf(),
        });
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = directory
        .open_with(name, &options)
        .map_err(|source| io_error("open construction input", Some(path), source))?
        .into_std();
    let opened = file
        .metadata()
        .map_err(|source| io_error("inspect construction input", Some(path), source))?;
    let after = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("reinspect construction input", Some(path), source))?;
    if !opened.is_file()
        || require_single_link && link_count(&opened) != 1
        || before.dev() != after.dev()
        || before.ino() != after.ino()
        || file_identity(&file)
            .map_err(|source| io_error("bind construction input", Some(path), source))?
            != (FileIdentity {
                device: after.dev(),
                inode: after.ino(),
            })
    {
        return Err(StaticPhpCliBootstrapError::UnsafeConstructionInput {
            path: path.to_path_buf(),
        });
    }
    Ok(file)
}

fn command_error(step: &'static str, source: processkit::Error) -> StaticPhpCliBootstrapError {
    let kind = if source.is_timeout() {
        StaticPhpCliCommandFailure::TimedOut {
            timeout: source.timeout_duration().unwrap_or_default(),
        }
    } else if source.is_cancelled() {
        StaticPhpCliCommandFailure::Cancelled
    } else if let Some(code) = source.code() {
        StaticPhpCliCommandFailure::Exited { code }
    } else if source.is_signalled() {
        StaticPhpCliCommandFailure::Signalled {
            signal: source.signal(),
        }
    } else if source.is_not_found() {
        StaticPhpCliCommandFailure::NotFound
    } else {
        StaticPhpCliCommandFailure::Failed
    };
    let diagnostic = source
        .diagnostic()
        .map(str::to_owned)
        .unwrap_or_else(|| source.to_string());
    StaticPhpCliBootstrapError::Command {
        step,
        kind,
        diagnostic,
    }
}

fn write_durable_file(
    path: &Path,
    bytes: &[u8],
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    budget.check()?;
    let mut file = File::create(path)
        .map_err(|source| io_error("create embedded provider patch", Some(path), source))?;
    file.write_all(bytes)
        .map_err(|source| io_error("write embedded provider patch", Some(path), source))?;
    file.sync_all()
        .map_err(|source| io_error("sync embedded provider patch", Some(path), source))?;
    budget.check()
}

fn validate_bytes_digest(
    artifact: &'static str,
    bytes: &[u8],
    expected: &str,
) -> Result<(), StaticPhpCliBootstrapError> {
    digest_result(artifact, expected, format!("{:x}", Sha256::digest(bytes)))
}

fn validate_file_digest_with_budget(
    artifact: &'static str,
    path: &Path,
    expected: &str,
    budget: &OperationBudget,
) -> Result<(), StaticPhpCliBootstrapError> {
    validate_file_digest_inner(artifact, path, expected, Some(budget))
}

fn validate_file_digest_inner(
    artifact: &'static str,
    path: &Path,
    expected: &str,
    budget: Option<&OperationBudget>,
) -> Result<(), StaticPhpCliBootstrapError> {
    if let Some(budget) = budget {
        budget.check()?;
    }
    let mut file =
        File::open(path).map_err(|source| io_error("open digest input", Some(path), source))?;
    validate_open_file_digest_with_budget(artifact, &mut file, expected, budget)
}

fn validate_open_file_digest(
    artifact: &'static str,
    file: &mut File,
    expected: &str,
) -> Result<(), StaticPhpCliBootstrapError> {
    validate_open_file_digest_with_budget(artifact, file, expected, None)
}

fn validate_open_file_digest_with_budget(
    artifact: &'static str,
    file: &mut File,
    expected: &str,
    budget: Option<&OperationBudget>,
) -> Result<(), StaticPhpCliBootstrapError> {
    if let Some(budget) = budget {
        budget.check()?;
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|source| io_error("rewind digest input", None, source))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        if let Some(budget) = budget {
            budget.check()?;
        }
        let count = file
            .read(&mut buffer)
            .map_err(|source| io_error("read digest input", None, source))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if let Some(budget) = budget {
        budget.check()?;
    }
    digest_result(artifact, expected, format!("{:x}", digest.finalize()))
}

fn digest_result(
    artifact: &'static str,
    expected: &str,
    found: String,
) -> Result<(), StaticPhpCliBootstrapError> {
    if found == expected {
        Ok(())
    } else {
        Err(StaticPhpCliBootstrapError::DigestMismatch {
            artifact,
            expected: expected.to_string(),
            found,
        })
    }
}

fn validate_published_output(
    output: &Path,
    expected: &str,
) -> Result<(), StaticPhpCliBootstrapError> {
    let parent = output
        .parent()
        .ok_or_else(|| StaticPhpCliBootstrapError::InvalidOutputPath {
            path: output.to_path_buf(),
        })?;
    let directory = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|source| io_error("open provider output directory", Some(parent), source))?;
    let name = Path::new(output.file_name().expect("validated output file name"));
    let mut file = open_regular_single_link(&directory, name)?;
    let metadata = file
        .metadata()
        .map_err(|source| io_error("inspect provider output", Some(output), source))?;
    if !metadata_is_executable(&metadata) {
        return Err(StaticPhpCliBootstrapError::PublishedOutputNotExecutable {
            path: output.to_path_buf(),
        });
    }
    validate_open_file_digest("provider executable", &mut file, expected)
}

fn open_regular_single_link(
    directory: &Dir,
    name: &Path,
) -> Result<File, StaticPhpCliBootstrapError> {
    let file = open_regular_file(directory, name)?;
    let metadata = file
        .metadata()
        .map_err(|source| io_error("inspect provider file", Some(name), source))?;
    if link_count(&metadata) != 1 {
        return Err(StaticPhpCliBootstrapError::ProviderFileHasMultipleLinks {
            path: name.to_path_buf(),
        });
    }
    Ok(file)
}

fn open_regular_file(directory: &Dir, name: &Path) -> Result<File, StaticPhpCliBootstrapError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).follow(FollowSymlinks::No);
    let file = directory
        .open_with(name, &options)
        .map_err(|source| io_error("open provider file", Some(name), source))?
        .into_std();
    if !file
        .metadata()
        .map_err(|source| io_error("inspect provider file", Some(name), source))?
        .is_file()
    {
        return Err(StaticPhpCliBootstrapError::InvalidPublishedOutput {
            path: name.to_path_buf(),
        });
    }
    Ok(file)
}

#[cfg(unix)]
fn set_executable(file: &File) -> Result<(), StaticPhpCliBootstrapError> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o755))
        .map_err(|source| io_error("make provider output executable", None, source))
}

#[cfg(not(unix))]
fn set_executable(_file: &File) -> Result<(), StaticPhpCliBootstrapError> {
    Ok(())
}

#[cfg(unix)]
fn metadata_is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn metadata_is_executable(_metadata: &fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn link_count(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(not(unix))]
fn link_count(_metadata: &fs::Metadata) -> u64 {
    1
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn file_identity(file: &File) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(not(unix))]
fn file_identity(file: &File) -> std::io::Result<FileIdentity> {
    Ok(FileIdentity {
        device: 0,
        inode: file.metadata()?.len(),
    })
}

fn revalidate_directory(directory: &BoundDirectory) -> Result<(), StaticPhpCliBootstrapError> {
    let current = open_syncable_directory(&directory.path)
        .and_then(|file| file_identity(&file))
        .map_err(|source| {
            io_error(
                "revalidate provider output directory",
                Some(&directory.path),
                source,
            )
        })?;
    if current != directory.identity {
        return Err(StaticPhpCliBootstrapError::OutputDirectoryReplaced {
            path: directory.path.clone(),
        });
    }
    Ok(())
}

fn revalidate_publication_lock(
    directory: &BoundDirectory,
) -> Result<(), StaticPhpCliBootstrapError> {
    let path = directory.path.join(&directory.lock_name);
    let lock = open_regular_single_link(&directory.directory, Path::new(&directory.lock_name))?;
    let identity = file_identity(&lock)
        .map_err(|source| io_error("revalidate provider publication lock", Some(&path), source))?;
    if identity != directory.lock_identity {
        return Err(StaticPhpCliBootstrapError::PublicationLockReplaced { path });
    }
    Ok(())
}

fn validate_current_output_identity(
    parent: &BoundDirectory,
    output_name: &OsStr,
    expected: FileIdentity,
) -> Result<(), StaticPhpCliBootstrapError> {
    let path = parent.path.join(output_name);
    let current = open_regular_file(&parent.directory, Path::new(output_name))?;
    let identity = file_identity(&current)
        .map_err(|source| io_error("inspect current provider output", Some(&path), source))?;
    if identity != expected {
        return Err(StaticPhpCliBootstrapError::OutputReplacedDuringPublication { path });
    }
    Ok(())
}

fn sync_directory(directory: &Dir, path: &Path) -> Result<(), StaticPhpCliBootstrapError> {
    let expected = directory.as_filelike_view::<File>();
    let expected = file_identity(&expected)
        .map_err(|source| io_error("inspect provider output directory", Some(path), source))?;
    let opened = open_syncable_directory(path).map_err(|source| {
        io_error(
            "open provider output directory for sync",
            Some(path),
            source,
        )
    })?;
    let opened_identity = file_identity(&opened).map_err(|source| {
        io_error(
            "inspect provider output directory for sync",
            Some(path),
            source,
        )
    })?;
    if opened_identity != expected {
        return Err(StaticPhpCliBootstrapError::OutputDirectoryReplaced {
            path: path.to_path_buf(),
        });
    }
    opened
        .sync_all()
        .map_err(|source| io_error("sync provider output directory", Some(path), source))?;

    let current = open_syncable_directory(path)
        .and_then(|file| file_identity(&file))
        .map_err(|source| {
            io_error(
                "revalidate provider output directory after sync",
                Some(path),
                source,
            )
        })?;
    if current != expected {
        return Err(StaticPhpCliBootstrapError::OutputDirectoryReplaced {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn io_error(
    operation: &'static str,
    path: Option<&Path>,
    source: std::io::Error,
) -> StaticPhpCliBootstrapError {
    StaticPhpCliBootstrapError::Io {
        operation,
        path: path.map(Path::to_path_buf),
        source,
    }
}

/// Stable reason a provider construction command did not complete successfully.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaticPhpCliCommandFailure {
    /// The command tree exceeded its monotonic deadline.
    TimedOut {
        /// Deadline applied to the failed command.
        timeout: Duration,
    },
    /// The caller stopped the command tree.
    Cancelled,
    /// The command exited with a nonzero status.
    Exited {
        /// Exact exit code.
        code: i32,
    },
    /// The command terminated because of a signal.
    Signalled {
        /// Signal number when the operating system reported one.
        signal: Option<i32>,
    },
    /// The configured executable was unavailable.
    NotFound,
    /// The command failed before producing a more specific reason.
    Failed,
}

/// Failure to reconstruct, publish, or reuse a reviewed provider executable.
#[derive(Debug, Error)]
pub enum StaticPhpCliBootstrapError {
    /// The provider cache root is a symbolic link or not a directory.
    #[error("reviewed provider cache is not a stable directory: {}", path.display())]
    InvalidProviderCache {
        /// Rejected cache root.
        path: PathBuf,
    },
    /// The cache root changed after Ripht opened it.
    #[error("reviewed provider cache changed during acquisition: {}", path.display())]
    ProviderCacheReplaced {
        /// Changed cache root.
        path: PathBuf,
    },
    /// Another acquisition is active for the same reviewed provider.
    #[error("reviewed provider acquisition is already active: {}", path.display())]
    AcquisitionBusy {
        /// Provider-specific cache lock.
        path: PathBuf,
    },
    /// The provider-specific cache lock changed while held.
    #[error("reviewed provider acquisition lock changed while held: {}", path.display())]
    AcquisitionLockReplaced {
        /// Changed lock path.
        path: PathBuf,
    },
    /// A reviewed acquisition URL is not HTTPS.
    #[error("{input} URL must use HTTPS: {value:?}")]
    UnsafeAcquisitionUrl {
        /// Catalog input being validated.
        input: &'static str,
        /// Rejected catalog value.
        value: String,
    },
    /// The acquired repository did not resolve to the reviewed commit.
    #[error("acquired provider commit mismatch: expected {expected}, found {found}")]
    SourceCommitMismatch {
        /// Reviewed commit.
        expected: String,
        /// Acquired checkout commit.
        found: String,
    },
    /// A tool path was not absolute.
    #[error("{tool} path must be absolute: {path}")]
    ToolPathNotAbsolute {
        /// Tool name.
        tool: &'static str,
        /// Rejected path.
        path: PathBuf,
    },
    /// A supplied tool path cannot be resolved.
    #[error("{tool} tool is unavailable at {}: {source}", path.display())]
    ToolUnavailable {
        /// Tool name.
        tool: &'static str,
        /// Supplied path.
        path: PathBuf,
        /// Filesystem failure.
        source: std::io::Error,
    },
    /// A supplied tool is not executable.
    #[error("{tool} tool is not executable: {}", path.display())]
    ToolNotExecutable {
        /// Tool name.
        tool: &'static str,
        /// Resolved path.
        path: PathBuf,
    },
    /// A supplied tool is not one stable regular file.
    #[error("{tool} tool is not one stable regular file: {}", path.display())]
    UnsafeToolFile {
        /// Tool name.
        tool: &'static str,
        /// Rejected path.
        path: PathBuf,
    },
    /// A supplied tool exceeds the staging bound.
    #[error("{tool} tool exceeds the {limit}-byte staging limit: {}", path.display())]
    ToolTooLarge {
        /// Tool name.
        tool: &'static str,
        /// Rejected path.
        path: PathBuf,
        /// Maximum accepted size.
        limit: u64,
    },
    /// A privately staged tool changed after validation.
    #[error("{tool} tool changed after validation: {}", path.display())]
    ToolChanged {
        /// Tool name.
        tool: &'static str,
        /// Changed private path.
        path: PathBuf,
    },
    /// A construction input is unavailable.
    #[error("{input} is unavailable at {}: {source}", path.display())]
    InputUnavailable {
        /// Input name.
        input: &'static str,
        /// Supplied path.
        path: PathBuf,
        /// Filesystem failure.
        source: std::io::Error,
    },
    /// A construction input has the wrong type.
    #[error("{input} has the wrong file type: {}", path.display())]
    InvalidInputType {
        /// Input name.
        input: &'static str,
        /// Resolved path.
        path: PathBuf,
    },
    /// The destination cannot name a file.
    #[error("provider output path cannot name a file: {}", path.display())]
    InvalidOutputPath {
        /// Rejected path.
        path: PathBuf,
    },
    /// A timeout is zero or cannot form a deadline.
    #[error("provider command timeout is invalid: {timeout:?}")]
    InvalidCommandTimeout {
        /// Rejected timeout.
        timeout: Duration,
    },
    /// Execution deadlines or output bounds are inconsistent.
    #[error(
        "invalid execution policy: command {command_timeout:?}, overall {overall_timeout:?}, shutdown grace {shutdown_grace:?}, output {output_limit_bytes} bytes"
    )]
    InvalidExecutionPolicy {
        /// Per-command timeout.
        command_timeout: Duration,
        /// Overall timeout.
        overall_timeout: Duration,
        /// TERM-to-KILL grace period.
        shutdown_grace: Duration,
        /// Output byte limit.
        output_limit_bytes: usize,
    },
    /// This platform cannot execute a retained bootstrap-tool identity.
    #[error("descriptor-bound bootstrap tool execution is unsupported on {operating_system}")]
    ToolExecutionUnsupported {
        /// Compiled operating system.
        operating_system: &'static str,
    },
    /// The reviewed-provider cache contains too many entries to inspect safely.
    #[error("reviewed provider cache {} exceeds its {limit}-entry limit", path.display())]
    ProviderCacheEntryLimit {
        /// Cache root.
        path: PathBuf,
        /// Maximum inspected entry count.
        limit: usize,
    },
    /// Unique quarantine-name generation exhausted its bounded attempts.
    #[error(
        "reviewed provider cache {} exhausted {attempts} quarantine-name attempts",
        path.display()
    )]
    QuarantineNameLimit {
        /// Cache root.
        path: PathBuf,
        /// Maximum attempted names.
        attempts: usize,
    },
    /// The complete reconstruction exhausted its budget.
    #[error("provider reconstruction exceeded its {timeout:?} phase budget")]
    OverallTimeout {
        /// Overall timeout.
        timeout: Duration,
    },
    /// An input or output digest differs from the catalog.
    #[error("{artifact} digest mismatch: expected {expected}, found {found}")]
    DigestMismatch {
        /// Artifact name.
        artifact: &'static str,
        /// Expected digest.
        expected: String,
        /// Found digest.
        found: String,
    },
    /// The micro archive has an unsafe shape.
    #[error("micro archive must contain exactly one bounded regular {MICRO_ARCHIVE_MEMBER} entry")]
    UnsafeMicroArchive,
    /// A command failed, timed out, or was cancelled.
    #[error("{step} failed ({kind:?}): {diagnostic}")]
    Command {
        /// Construction step.
        step: &'static str,
        /// Stable failure classification.
        kind: StaticPhpCliCommandFailure,
        /// Bounded diagnostic captured from the command.
        diagnostic: String,
    },
    /// A caller-supplied file changed type or identity while being bound.
    #[error("construction input is not one stable regular file: {}", path.display())]
    UnsafeConstructionInput {
        /// Rejected input path.
        path: PathBuf,
    },
    /// Create mode refused an existing output.
    #[error("provider output already exists: {}", path.display())]
    OutputAlreadyExists {
        /// Existing path.
        path: PathBuf,
    },
    /// Replace mode requires an existing output.
    #[error("provider output does not exist: {}", path.display())]
    OutputMissing {
        /// Missing path.
        path: PathBuf,
    },
    /// A provider file has another hard link.
    #[error("provider file must have exactly one link: {}", path.display())]
    ProviderFileHasMultipleLinks {
        /// Rejected path.
        path: PathBuf,
    },
    /// A published output is not a regular file.
    #[error("published provider output is not a regular file: {}", path.display())]
    InvalidPublishedOutput {
        /// Rejected path.
        path: PathBuf,
    },
    /// A published output lacks execute permission.
    #[error("published provider output is not executable: {}", path.display())]
    PublishedOutputNotExecutable {
        /// Rejected path.
        path: PathBuf,
    },
    /// The output changed during publication.
    #[error("provider output changed during publication: {}", path.display())]
    OutputReplacedDuringPublication {
        /// Changed path.
        path: PathBuf,
    },
    /// The output directory changed during publication.
    #[error("provider output directory changed during publication: {}", path.display())]
    OutputDirectoryReplaced {
        /// Changed path.
        path: PathBuf,
    },
    /// The sibling publication lock changed while held.
    #[error("provider publication lock changed during publication: {}", path.display())]
    PublicationLockReplaced {
        /// Changed lock path.
        path: PathBuf,
    },
    /// The sibling publication lock is not one private regular file.
    #[error("provider publication lock is unsafe: {}", path.display())]
    InvalidPublicationLock {
        /// Rejected lock path.
        path: PathBuf,
    },
    /// Another construction is using the same destination.
    #[error("provider publication is already active: {}", path.display())]
    PublicationBusy {
        /// Locked sibling path.
        path: PathBuf,
    },
    /// Replacement failed and rollback could not restore the old file.
    #[error("provider replacement failed at {} and rollback failed: {rollback}; original failure: {cause}", path.display())]
    ReplacementRollbackFailed {
        /// Destination path.
        path: PathBuf,
        /// Original failure.
        cause: Box<StaticPhpCliBootstrapError>,
        /// Rollback failure.
        rollback: Box<StaticPhpCliBootstrapError>,
    },
    /// Create failed after publication and cleanup could not complete durably.
    #[error("provider creation failed at {} and cleanup failed: {cleanup}; original failure: {cause}", path.display())]
    CreatedOutputCleanupFailed {
        /// Destination path.
        path: PathBuf,
        /// Original failure.
        cause: Box<StaticPhpCliBootstrapError>,
        /// Cleanup failure.
        cleanup: Box<StaticPhpCliBootstrapError>,
    },
    /// A filesystem operation failed.
    #[error("failed to {operation}{}: {source}", path.as_ref().map(|path| format!(" at {}", path.display())).unwrap_or_default())]
    Io {
        /// Operation name.
        operation: &'static str,
        /// Affected path.
        path: Option<PathBuf>,
        /// Filesystem failure.
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::time::Duration;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use processkit::JobRunner;
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    use super::*;

    fn reviewed_fixture(bytes: &[u8]) -> ReviewedStaticPhpCliProvider {
        ReviewedStaticPhpCliProvider::fixture(
            ProviderPin::new(
                "static-php-cli",
                "fixture",
                crate::static_php_cli_execution_target().unwrap(),
                digest(bytes),
            )
            .unwrap(),
        )
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn operation_budget(duration: Duration) -> OperationBudget {
        OperationBudget {
            deadline: Instant::now() + duration,
            timeout: duration,
        }
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::PermissionsExt;

        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn validated_tool_binds_and_executes_native_bytes() {
        let source = if Path::new("/usr/bin/true").is_file() {
            Path::new("/usr/bin/true")
        } else {
            Path::new("/bin/true")
        };
        let tool = validate_tool("true", source).unwrap();
        let staged = tool.execution_path().unwrap();

        #[cfg(target_os = "macos")]
        assert_eq!(staged, fs::canonicalize(source).unwrap());
        #[cfg(not(target_os = "macos"))]
        assert_ne!(staged, fs::canonicalize(source).unwrap());
        assert!(
            std::process::Command::new(staged)
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(unix)]
    #[test]
    fn validated_tool_accepts_a_hard_linked_system_shape() {
        let root = tempdir().unwrap();
        let source = root.path().join("tool");
        write_executable(&source, b"#!/bin/sh\nprintf trusted");
        fs::hard_link(&source, root.path().join("system-alias")).unwrap();

        #[cfg(target_os = "macos")]
        assert!(validate_tool("fixture", &source).is_err());
        #[cfg(not(target_os = "macos"))]
        {
            let tool = validate_tool("fixture", &source).unwrap();
            let output = std::process::Command::new(tool.execution_path().unwrap())
                .output()
                .unwrap();

            assert!(output.status.success());
            assert_eq!(output.stdout, b"trusted");
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_source_tool_path_cannot_change_executed_bytes() {
        let root = tempdir().unwrap();
        let source = root.path().join("tool");
        write_executable(&source, b"#!/bin/sh\nprintf trusted");
        let tool = validate_tool("fixture", &source).unwrap();
        fs::remove_file(&source).unwrap();
        write_executable(&source, b"#!/bin/sh\nprintf foreign");

        #[cfg(target_os = "macos")]
        assert!(tool.execution_path().is_err());
        #[cfg(not(target_os = "macos"))]
        {
            let output = std::process::Command::new(tool.execution_path().unwrap())
                .output()
                .unwrap();

            assert!(output.status.success());
            assert_eq!(output.stdout, b"trusted");
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_private_staged_tool_path_is_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let source = root.path().join("tool");
        write_executable(&source, b"#!/bin/sh\nprintf trusted");
        let tool = validate_tool("fixture", &source).unwrap();
        let staged = tool.executable.path.clone();
        fs::set_permissions(staged.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&staged, staged.with_extension("retired")).unwrap();
        write_executable(&staged, b"#!/bin/sh\nprintf foreign");

        let error = tool.execution_path().unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::ToolChanged { .. }
        ));
    }

    #[test]
    fn execution_policy_rejects_unbounded_shutdown_grace() {
        let zero = StaticPhpCliBootstrapExecution::new(
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::ZERO,
            4096,
        );
        let overflow = StaticPhpCliBootstrapExecution::new(
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::MAX,
            4096,
        );

        assert!(matches!(
            zero.unwrap_err(),
            StaticPhpCliBootstrapError::InvalidExecutionPolicy {
                shutdown_grace: Duration::ZERO,
                ..
            }
        ));
        assert!(matches!(
            overflow.unwrap_err(),
            StaticPhpCliBootstrapError::InvalidExecutionPolicy {
                shutdown_grace: Duration::MAX,
                ..
            }
        ));
    }

    #[test]
    fn provider_cache_scan_rejects_excess_entries() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"entry limit fixture");
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        for index in 0..MAX_PROVIDER_CACHE_ENTRIES {
            fs::write(cache.root().join(format!("foreign-{index}")), b"").unwrap();
        }

        let error =
            read_cache_names(&bound, &operation_budget(Duration::from_secs(5))).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::ProviderCacheEntryLimit {
                limit: MAX_PROVIDER_CACHE_ENTRIES,
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn valid_cache_entry_skips_acquisition_commands() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let bytes = b"reviewed provider cache entry";
        let reviewed = reviewed_fixture(bytes);
        let output = cache.provider_path(&reviewed);
        fs::write(&output, bytes).unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o700)).unwrap();
        let unavailable = if Path::new("/usr/bin/true").is_file() {
            Path::new("/usr/bin/true")
        } else {
            Path::new("/bin/true")
        };
        let tools = ReviewedProviderAcquisitionTools::new(
            unavailable,
            unavailable,
            unavailable,
            unavailable,
            unavailable,
            unavailable,
        )
        .unwrap();
        let execution = StaticPhpCliBootstrapExecution::new(
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_millis(100),
            4096,
        )
        .unwrap();

        let acquired =
            acquire_reviewed_static_php_cli_provider(&reviewed, &cache, &tools, &execution)
                .await
                .unwrap();

        assert_eq!(acquired.path(), output);
        assert_eq!(
            acquired.disposition(),
            ProviderExecutableDisposition::Reused
        );
    }

    #[test]
    fn provider_cache_lock_excludes_a_concurrent_acquisition() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"lock fixture");
        let first =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        let contender_cache = cache.clone();
        let contender_reviewed = reviewed.clone();
        let contender = std::thread::spawn(move || {
            bind_provider_cache(
                &contender_cache,
                &contender_reviewed,
                &operation_budget(Duration::from_secs(5)),
            )
            .err()
            .expect("concurrent acquisition must not acquire the held lock")
        });

        let error = contender.join().unwrap();
        drop(first);

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::AcquisitionBusy { .. }
        ));
    }

    #[test]
    fn provider_cache_rejects_a_replaced_acquisition_lock() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"replaced lock fixture");
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        let lock = cache.root().join(&bound.lock_name);
        fs::rename(&lock, cache.root().join("retired-lock")).unwrap();
        fs::write(&lock, b"replacement").unwrap();

        let error = revalidate_provider_cache(&bound).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::AcquisitionLockReplaced { .. }
        ));
    }

    #[test]
    fn interrupted_acquisition_is_quarantined_under_the_cache_lock() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"recovery fixture");
        let stage_name = format!("{}abandoned", acquisition_stage_prefix(&reviewed));
        fs::create_dir(cache.root().join(&stage_name)).unwrap();
        fs::write(cache.root().join(&stage_name).join("partial"), b"partial").unwrap();
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));

        recover_interrupted_acquisitions(
            &bound,
            &reviewed,
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap();

        let names = fs::read_dir(cache.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name == &stage_name));
        assert!(
            names
                .iter()
                .any(|name| name.starts_with(&bound.quarantine_prefix))
        );
    }

    #[test]
    fn repeated_interrupted_acquisitions_keep_quarantine_growth_bounded() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"bounded recovery fixture");
        let stage_prefix = acquisition_stage_prefix(&reviewed);
        for generation in 0..(MAX_PROVIDER_QUARANTINE_ENTRIES + 8) {
            let stage = cache.root().join(format!("{stage_prefix}{generation}"));
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join("partial"), b"partial").unwrap();
        }
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));

        recover_interrupted_acquisitions(
            &bound,
            &reviewed,
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap();

        let names = fs::read_dir(cache.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name.starts_with(&stage_prefix)));
        assert!(
            names
                .iter()
                .filter(|name| name.starts_with(&bound.quarantine_prefix))
                .count()
                <= MAX_PROVIDER_QUARANTINE_ENTRIES
        );
    }

    #[test]
    fn repeated_invalid_cache_entries_keep_quarantine_growth_bounded() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"bounded invalidation fixture");
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        let name = OsStr::new("invalid-provider");
        for generation in 0..(MAX_PROVIDER_QUARANTINE_ENTRIES + 8) {
            fs::write(cache.root().join(name), generation.to_string()).unwrap();
            quarantine_cache_entry(&bound, name, &operation_budget(Duration::from_secs(5)))
                .unwrap();
        }

        let quarantine_count = fs::read_dir(cache.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(&bound.quarantine_prefix))
            .count();
        assert!(quarantine_count <= MAX_PROVIDER_QUARANTINE_ENTRIES);
    }

    #[test]
    fn quarantine_retirement_is_scoped_to_the_held_provider_lock() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"owned quarantine fixture");
        let foreign = reviewed_fixture(b"foreign quarantine fixture");
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        for generation in 0..(MAX_PROVIDER_QUARANTINE_ENTRIES + 2) {
            let owned = cache
                .root()
                .join(format!("{}{generation}", bound.quarantine_prefix));
            fs::create_dir(&owned).unwrap();
            fs::write(owned.join("entry"), b"owned").unwrap();
        }
        let foreign_name = format!(".quarantine-{}-foreign", foreign.pin().executable_sha256());
        fs::write(cache.root().join(&foreign_name), b"foreign").unwrap();

        retire_quarantine_entries(&bound, &operation_budget(Duration::from_secs(5))).unwrap();

        assert_eq!(
            fs::read(cache.root().join(foreign_name)).unwrap(),
            b"foreign"
        );
    }

    #[test]
    fn quarantine_retirement_does_not_delete_a_foreign_replacement() {
        let root = tempdir().unwrap();
        let cache = ReviewedProviderCache::open(root.path()).unwrap();
        let reviewed = reviewed_fixture(b"foreign replacement fixture");
        let bound =
            bind_provider_cache(&cache, &reviewed, &operation_budget(Duration::from_secs(5)))
                .unwrap_or_else(|error| panic!("failed to bind provider cache: {error}"));
        let name = OsString::from(format!("{}fixture", bound.quarantine_prefix));
        let quarantined = cache.root().join(&name);
        fs::create_dir(&quarantined).unwrap();
        fs::write(quarantined.join("owned"), b"owned").unwrap();
        let moved = cache.root().join("foreign-moved-original");

        let retired = retire_quarantine_entry_with(
            &bound,
            &name,
            &operation_budget(Duration::from_secs(5)),
            || {
                fs::rename(&quarantined, &moved).unwrap();
                fs::create_dir(&quarantined).unwrap();
                fs::write(quarantined.join("foreign"), b"foreign").unwrap();
            },
        )
        .unwrap();

        assert!(!retired);
        assert_eq!(fs::read(quarantined.join("foreign")).unwrap(), b"foreign");
        assert_eq!(fs::read(moved.join("owned")).unwrap(), b"owned");
    }

    fn write_micro_archive(path: &Path, entries: &[(&str, tar::EntryType, &[u8])]) {
        let encoder = GzEncoder::new(File::create(path).unwrap(), Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (name, entry_type, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_entry_type(*entry_type);
            header.set_mode(0o755);
            header.set_size(bytes.len() as u64);
            header.set_cksum();
            archive.append(&header, Cursor::new(*bytes)).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
    }

    fn publication_lock_excludes(
        publication: ProviderExecutablePublication,
        initial: Option<&[u8]>,
    ) {
        let root = tempdir().unwrap();
        let output = root.path().join("provider");
        if let Some(initial) = initial {
            fs::write(&output, initial).unwrap();
        }
        let first = prepare_output(
            &output,
            publication,
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap();
        let contender_output = output.clone();
        let contender = std::thread::spawn(move || {
            match prepare_output(
                &contender_output,
                publication,
                &operation_budget(Duration::from_secs(5)),
            ) {
                Ok(_) => panic!("concurrent publisher acquired the held lock"),
                Err(error) => error,
            }
        });

        let error = contender.join().unwrap();
        drop(first);
        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::PublicationBusy { .. }
        ));
    }

    fn publication_fixture(
        old: Option<&[u8]>,
        pending: &[u8],
    ) -> (
        tempfile::TempDir,
        BoundDirectory,
        tempfile::TempDir,
        Dir,
        File,
        PathBuf,
    ) {
        let root = tempdir().unwrap();
        let output = root.path().join("provider");
        if let Some(bytes) = old {
            fs::write(&output, bytes).unwrap();
        }
        let mode = if old.is_some() {
            ProviderExecutablePublication::Replace
        } else {
            ProviderExecutablePublication::Create
        };
        let parent =
            prepare_output(&output, mode, &operation_budget(Duration::from_secs(5))).unwrap();
        let stage = tempfile::Builder::new()
            .prefix(".publication-test-")
            .tempdir_in(&parent.path)
            .unwrap();
        fs::write(stage.path().join("provider"), pending).unwrap();
        let stage_dir = parent
            .directory
            .open_dir_nofollow(stage.path().file_name().unwrap())
            .unwrap();
        let pending = open_regular_single_link(&stage_dir, Path::new("provider")).unwrap();
        (root, parent, stage, stage_dir, pending, output)
    }

    #[test]
    fn create_failure_removes_the_published_output() {
        let (_root, parent, _stage_guard, stage, mut pending, output) =
            publication_fixture(None, b"new");
        let error = publish(
            &parent,
            &stage,
            &mut pending,
            &output,
            ProviderExecutablePublication::Create,
            &digest(b"different"),
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::DigestMismatch { .. }
        ));
        assert!(!output.exists());
    }

    #[test]
    fn failed_replace_restores_the_exact_old_file() {
        let (_root, parent, _stage_guard, stage, mut pending, output) =
            publication_fixture(Some(b"old"), b"new");
        let error = publish(
            &parent,
            &stage,
            &mut pending,
            &output,
            ProviderExecutablePublication::Replace,
            &digest(b"different"),
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::DigestMismatch { .. }
        ));
        assert_eq!(fs::read(output).unwrap(), b"old");
    }

    #[test]
    fn concurrent_create_cannot_enter_publication() {
        publication_lock_excludes(ProviderExecutablePublication::Create, None);
    }

    #[test]
    fn concurrent_replace_cannot_enter_publication() {
        publication_lock_excludes(ProviderExecutablePublication::Replace, Some(b"old"));
    }

    #[test]
    fn expired_filesystem_budget_does_not_publish_output() {
        let (_root, parent, _stage_guard, stage, mut pending, output) =
            publication_fixture(None, b"new");
        let budget = OperationBudget {
            deadline: Instant::now(),
            timeout: Duration::from_nanos(1),
        };

        let error = publish(
            &parent,
            &stage,
            &mut pending,
            &output,
            ProviderExecutablePublication::Create,
            &digest(b"new"),
            &budget,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::OverallTimeout { .. }
        ));
        assert!(!output.exists());
    }

    #[test]
    fn create_cleanup_preserves_a_foreign_replacement() {
        let (root, parent, _stage_guard, stage, pending, output) =
            publication_fixture(None, b"new");
        let pending_identity = file_identity(&pending).unwrap();
        stage
            .hard_link("provider", &parent.directory, "provider")
            .unwrap();
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"foreign").unwrap();
        fs::rename(&foreign, &output).unwrap();

        let error = cleanup_created_output(
            &parent,
            OsStr::new("provider"),
            &output,
            pending_identity,
            StaticPhpCliBootstrapError::UnsafeMicroArchive,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::CreatedOutputCleanupFailed { .. }
        ));
        assert_eq!(fs::read(output).unwrap(), b"foreign");
    }

    #[test]
    fn replace_rollback_preserves_a_foreign_replacement() {
        let (root, parent, _stage_guard, stage, pending, output) =
            publication_fixture(Some(b"old"), b"new");
        let pending_identity = file_identity(&pending).unwrap();
        parent
            .directory
            .hard_link("provider", &stage, "backup")
            .unwrap();
        stage
            .rename("provider", &parent.directory, "provider")
            .unwrap();
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"foreign").unwrap();
        fs::rename(&foreign, &output).unwrap();

        let error = rollback_replacement(
            &parent,
            &stage,
            OsStr::new("provider"),
            &output,
            pending_identity,
            StaticPhpCliBootstrapError::UnsafeMicroArchive,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::ReplacementRollbackFailed { .. }
        ));
        assert_eq!(fs::read(output).unwrap(), b"foreign");
    }

    #[test]
    fn rust_archive_reader_extracts_one_regular_micro() {
        let root = tempdir().unwrap();
        let archive = root.path().join("micro.tar.gz");
        let output = root.path().join(MICRO_ARCHIVE_MEMBER);
        write_micro_archive(
            &archive,
            &[(MICRO_ARCHIVE_MEMBER, tar::EntryType::Regular, b"micro")],
        );

        extract_micro_archive(&archive, &output, &operation_budget(Duration::from_secs(5)))
            .unwrap();

        assert_eq!(fs::read(output).unwrap(), b"micro");
    }

    #[test]
    fn rust_archive_reader_rejects_multiple_entries() {
        let root = tempdir().unwrap();
        let archive = root.path().join("micro.tar.gz");
        let output = root.path().join(MICRO_ARCHIVE_MEMBER);
        write_micro_archive(
            &archive,
            &[
                (MICRO_ARCHIVE_MEMBER, tar::EntryType::Regular, b"micro"),
                ("extra", tar::EntryType::Regular, b"extra"),
            ],
        );

        let error =
            extract_micro_archive(&archive, &output, &operation_budget(Duration::from_secs(5)))
                .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::UnsafeMicroArchive
        ));
        assert!(!output.exists());
    }

    #[test]
    fn rust_archive_reader_rejects_link_and_special_entries() {
        for entry_type in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Directory,
            tar::EntryType::Fifo,
        ] {
            let root = tempdir().unwrap();
            let archive = root.path().join("micro.tar.gz");
            let output = root.path().join(MICRO_ARCHIVE_MEMBER);
            write_micro_archive(&archive, &[(MICRO_ARCHIVE_MEMBER, entry_type, b"")]);

            let error =
                extract_micro_archive(&archive, &output, &operation_budget(Duration::from_secs(5)))
                    .unwrap_err();

            assert!(matches!(
                error,
                StaticPhpCliBootstrapError::UnsafeMicroArchive
            ));
            assert!(!output.exists());
        }
    }

    #[test]
    #[cfg(unix)]
    fn prepare_output_binds_the_canonical_parent() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let real = root.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = root.path().join("alias");
        symlink(&real, &alias).unwrap();

        let parent = prepare_output(
            &alias.join("provider"),
            ProviderExecutablePublication::Create,
            &operation_budget(Duration::from_secs(5)),
        )
        .unwrap();

        assert_eq!(parent.path, real.canonicalize().unwrap());
        assert_eq!(
            canonical_output_path(&alias.join("provider")).unwrap(),
            real.canonicalize().unwrap().join("provider")
        );
    }

    #[test]
    fn directory_sync_rejects_a_replaced_path() {
        let root = tempdir().unwrap();
        let path = root.path().join("output");
        fs::create_dir(&path).unwrap();
        let directory = Dir::open_ambient_dir(&path, ambient_authority()).unwrap();
        let displaced = root.path().join("displaced");
        fs::rename(&path, &displaced).unwrap();
        fs::create_dir(&path).unwrap();

        let error = sync_directory(&directory, &path).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliBootstrapError::OutputDirectoryReplaced { .. }
        ));
    }

    #[test]
    #[cfg(unix)]
    fn construction_input_refuses_symlinks_and_hard_links() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let input = root.path().join("micro.tar.gz");
        fs::write(&input, b"micro").unwrap();
        let alias = root.path().join("alias.tar.gz");
        symlink(&input, &alias).unwrap();
        assert!(matches!(
            open_bound_input(&alias).unwrap_err(),
            StaticPhpCliBootstrapError::UnsafeConstructionInput { .. }
                | StaticPhpCliBootstrapError::Io { .. }
        ));

        let hard_link = root.path().join("hard-link.tar.gz");
        fs::hard_link(&input, &hard_link).unwrap();
        assert!(matches!(
            open_bound_input(&input).unwrap_err(),
            StaticPhpCliBootstrapError::UnsafeConstructionInput { .. }
        ));
    }

    #[tokio::test]
    async fn timeout_terminates_command_descendants() {
        let root = tempdir().unwrap();
        let marker = root.path().join("survived");
        let command = Command::new("/bin/sh").arg("-c").arg(format!(
            "(sleep 1; printf survived > '{}') & sleep 30",
            marker.display()
        ));
        let execution = StaticPhpCliBootstrapExecution::new(
            Duration::from_millis(100),
            Duration::from_secs(2),
            Duration::from_millis(100),
            4 * 1024,
        )
        .unwrap();
        let deadline = Instant::now() + execution.overall_timeout();

        let error = run_command(
            &JobRunner::new(),
            command,
            "descendant timeout proof",
            &execution,
            deadline,
        )
        .await
        .unwrap_err();
        tokio::time::sleep(Duration::from_millis(1_100)).await;

        assert!(matches!(error, StaticPhpCliBootstrapError::Command { .. }));
        assert!(!marker.exists());
    }
}
