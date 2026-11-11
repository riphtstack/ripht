//! Pinned runtime-provider validation and command planning.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions as CapOpenOptions};
use processkit::{Command, JobRunner, Outcome, OutputBufferPolicy, ProcessRunner};
use ripht_runtime_manifest::{BuiltExtensions, ProviderPin, RuntimeTargetTriple};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::spc_output::{stage_directory_replay_archive, stage_regular_replay_file};
use crate::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind,
    ResolvedArtifactRepresentation, RuntimeBuildLock, RuntimeBuildLockCreateError, RuntimeRecipe,
};

const STATIC_PHP_CLI_PROVIDER: &str = "static-php-cli";

/// A provider command bound to validated executable bytes, arguments, and environment entries.
///
/// Arguments remain distinct operating-system strings and execution never invokes a shell. Linux
/// executes through a procfs path that names Ripht's retained descriptor. The same stable path is
/// supplied as `argv[0]`, allowing a self-reading provider and its PHP subprocesses to reopen the
/// exact file for the complete command tree. macOS revalidates the private staged pathname against
/// the retained descriptor immediately before processkit launches it and fails if either changed.
#[derive(Clone, Debug)]
pub struct ProviderCommandPlan {
    executable: PathBuf,
    _executable_lease: Arc<StagedProviderExecutable>,
    source_lease: Option<Arc<StagedSourceArchives>>,
    craft_manifest: Option<Arc<StagedCraftManifest>>,
    working_directory: Arc<BoundWorkingDirectory>,
    provider: ProviderPin,
    current_directory: PathBuf,
    arguments: Vec<OsString>,
    environment: BTreeMap<OsString, OsString>,
}

impl PartialEq for ProviderCommandPlan {
    fn eq(&self, other: &Self) -> bool {
        self.executable == other.executable
            && self.provider == other.provider
            && self.current_directory == other.current_directory
            && self.arguments == other.arguments
            && self.environment == other.environment
    }
}

impl Eq for ProviderCommandPlan {}

impl ProviderCommandPlan {
    /// Returns the identity an executor must revalidate immediately before invocation.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns the directory in which the provider must run.
    pub fn current_directory(&self) -> &Path {
        &self.current_directory
    }

    /// Returns arguments in their exact invocation order.
    pub fn arguments(&self) -> &[OsString] {
        &self.arguments
    }

    /// Returns the deterministic environment overlay in key order.
    pub fn environment(&self) -> &BTreeMap<OsString, OsString> {
        &self.environment
    }

    /// Executes the provider file bound to this plan.
    ///
    /// # Errors
    ///
    /// Returns an error if the open executable no longer matches the provider identity, macOS can
    /// no longer prove the private path names that open file, Linux cannot expose the retained
    /// descriptor through procfs, or the bounded process runner fails.
    pub async fn execute(
        &self,
        execution: &ProviderCommandExecution,
    ) -> Result<ProviderCommandOutput, ProviderCommandExecutionError> {
        self.validate_execution_inputs()?;
        let executable = self._executable_lease.execution_path(&self.provider)?;
        let working_directory = self.working_directory.execution_path()?;
        let arguments = self.execution_arguments()?;
        let mut command = provider_process_command(executable)
            .current_dir(working_directory)
            .args(arguments.iter())
            .envs(self.environment.iter())
            .timeout(execution.timeout)
            .timeout_grace(execution.shutdown_grace)
            .output_buffer(
                OutputBufferPolicy::unbounded().with_max_bytes(execution.output_limit_bytes),
            );
        if let Some(cancellation) = &execution.cancellation {
            command = command.cancel_on(cancellation.inner.clone());
        }
        let result = JobRunner::new().output_bytes(&command).await;
        self.validate_execution_inputs()?;
        let result = result.map_err(ProviderCommandExecutionError::Execution)?;
        Ok(ProviderCommandOutput {
            stdout: result.stdout().clone(),
            stderr: result.stderr().to_string(),
            outcome: ProviderCommandOutcome::from_processkit(result.outcome()),
            truncated: result.truncated(),
        })
    }

    fn validate_execution_inputs(&self) -> Result<(), ProviderCommandExecutionError> {
        self._executable_lease.validate_open(&self.provider)?;
        self.working_directory.validate()?;
        if let Some(craft_manifest) = &self.craft_manifest {
            craft_manifest.validate()?;
        }
        if let Some(source_lease) = &self.source_lease {
            source_lease.validate()?;
        }
        Ok(())
    }

    fn execution_arguments(&self) -> Result<Vec<OsString>, ProviderCommandExecutionError> {
        let mut arguments = self.arguments.clone();
        if let Some(craft_manifest) = &self.craft_manifest {
            let Some(craft_path) = arguments.last_mut() else {
                return Err(ProviderCommandExecutionError::CraftManifestChanged {
                    path: craft_manifest.path.clone(),
                    source: io::Error::other("craft command has no manifest argument"),
                });
            };
            *craft_path = craft_manifest.execution_path()?.into_os_string();
        }
        Ok(arguments)
    }
}

fn provider_process_command(executable: PathBuf) -> Command {
    let command = Command::new(&executable);
    #[cfg(target_os = "linux")]
    let command = command.arg0(executable);
    command
}

/// Deadlines, cleanup, output, and cancellation policy for one provider command.
#[derive(Clone, Debug)]
pub struct ProviderCommandExecution {
    timeout: Duration,
    shutdown_grace: Duration,
    output_limit_bytes: usize,
    cancellation: Option<ProviderCommandCancellation>,
}

impl ProviderCommandExecution {
    /// Creates a bounded provider-command execution policy.
    pub fn new(
        timeout: Duration,
        shutdown_grace: Duration,
        output_limit_bytes: usize,
    ) -> Result<Self, ProviderCommandExecutionError> {
        if timeout.is_zero()
            || timeout > Duration::from_secs(i64::MAX as u64)
            || shutdown_grace.is_zero()
            || shutdown_grace > Duration::from_secs(i64::MAX as u64)
            || output_limit_bytes == 0
        {
            return Err(ProviderCommandExecutionError::InvalidPolicy {
                timeout,
                shutdown_grace,
                output_limit_bytes,
            });
        }
        Ok(Self {
            timeout,
            shutdown_grace,
            output_limit_bytes,
            cancellation: None,
        })
    }

    /// Cancels the command tree when `cancellation` fires.
    #[must_use]
    pub fn cancel_on(mut self, cancellation: ProviderCommandCancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the command deadline.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the TERM-to-KILL grace period.
    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace
    }

    /// Returns the maximum retained output size.
    pub fn output_limit_bytes(&self) -> usize {
        self.output_limit_bytes
    }
}

/// Cancellation authority for one provider command tree.
#[derive(Clone, Debug, Default)]
pub struct ProviderCommandCancellation {
    inner: processkit::CancellationToken,
}

impl ProviderCommandCancellation {
    /// Requests cancellation of the command and its descendants.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// Stable outcome of one bounded provider command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProviderCommandOutcome {
    /// The provider exited with this code.
    Exited(i32),
    /// The provider was terminated by a signal.
    Signaled(Option<i32>),
    /// The provider exceeded its command deadline.
    TimedOut,
    /// The provider exceeded an output-inactivity deadline.
    InactivityTimedOut,
    /// Processkit reported an outcome added after this Ripht version.
    Unknown,
}

impl ProviderCommandOutcome {
    fn from_processkit(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Exited(code) => Self::Exited(code),
            Outcome::Signalled(signal) => Self::Signaled(signal),
            Outcome::TimedOut => Self::TimedOut,
            Outcome::InactivityTimedOut => Self::InactivityTimedOut,
            _ => Self::Unknown,
        }
    }
}

/// Captured, bounded output from one provider command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderCommandOutput {
    stdout: Vec<u8>,
    stderr: String,
    outcome: ProviderCommandOutcome,
    truncated: bool,
}

impl ProviderCommandOutput {
    /// Returns raw provider stdout.
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    /// Returns provider stderr.
    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    /// Returns how the command ended.
    pub fn outcome(&self) -> ProviderCommandOutcome {
        self.outcome
    }

    /// Returns whether the configured buffer discarded output.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Returns whether the provider exited successfully.
    pub fn is_success(&self) -> bool {
        self.outcome == ProviderCommandOutcome::Exited(0)
    }
}

/// Static PHP CLI inputs derived from one provider-independent runtime recipe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliBuildPlan {
    craft: String,
    craft_path: PathBuf,
    command: ProviderCommandPlan,
    source_locations: BTreeMap<String, String>,
}

impl StaticPhpCliBuildPlan {
    /// Returns the exact `craft.yml` contents staged for execution.
    pub fn craft(&self) -> &str {
        &self.craft
    }

    /// Returns the path at which the craft manifest must be staged.
    pub fn craft_path(&self) -> &Path {
        &self.craft_path
    }

    /// Returns the shell-free Static PHP CLI craft invocation.
    pub fn command(&self) -> &ProviderCommandPlan {
        &self.command
    }

    /// Returns validated provider-local URLs for digest-pinned source overrides.
    pub fn source_locations(&self) -> &BTreeMap<String, String> {
        &self.source_locations
    }
}

/// One validated output-identity set emitted by Static PHP CLI resolution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliOutput {
    recipe_sha256: String,
    provider_version: String,
    php_version: String,
    target: RuntimeTargetTriple,
    resolved_extensions: BuiltExtensions,
    artifacts: Vec<ResolvedArtifact>,
}

impl StaticPhpCliOutput {
    pub(crate) fn new_validated(
        recipe_sha256: String,
        provider_version: impl Into<String>,
        php_version: impl Into<String>,
        target: RuntimeTargetTriple,
        resolved_extensions: BuiltExtensions,
        artifacts: Vec<ResolvedArtifact>,
    ) -> Self {
        Self {
            recipe_sha256,
            provider_version: provider_version.into(),
            php_version: php_version.into(),
            target,
            resolved_extensions,
            artifacts,
        }
    }

    /// Returns the exact Static PHP CLI version that emitted the output.
    pub fn provider_version(&self) -> &str {
        &self.provider_version
    }

    /// Returns the exact PHP patch version reported by the resolved source.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the exact output target.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns the static extension closure from the provider manifest, with each
    /// extension's provenance, origin, version, and artifact.
    pub fn resolved_extensions(&self) -> &BuiltExtensions {
        &self.resolved_extensions
    }

    /// Returns the digest-pinned artifact identities emitted by resolution.
    pub fn artifacts(&self) -> &[ResolvedArtifact] {
        &self.artifacts
    }
}

/// A Static PHP CLI executable whose file, target, and digest match one provider pin.
#[derive(Clone, Debug)]
pub struct StaticPhpCliProvider {
    executable: Arc<StagedProviderExecutable>,
    pin: ProviderPin,
    execution_target: RuntimeTargetTriple,
}

impl PartialEq for StaticPhpCliProvider {
    fn eq(&self, other: &Self) -> bool {
        self.executable.path == other.executable.path
            && self.pin == other.pin
            && self.execution_target == other.execution_target
    }
}

impl Eq for StaticPhpCliProvider {}

#[derive(Debug)]
struct StagedProviderExecutable {
    directory: Option<tempfile::TempDir>,
    path: PathBuf,
    file: File,
}

impl StagedProviderExecutable {
    #[cfg(target_os = "linux")]
    fn execution_path(&self, _pin: &ProviderPin) -> Result<PathBuf, ProviderCommandExecutionError> {
        use std::os::fd::AsRawFd;

        let path = Path::new("/proc")
            .join(std::process::id().to_string())
            .join("fd")
            .join(self.file.as_raw_fd().to_string());
        let descriptor_metadata = fs::metadata(&path).map_err(|source| {
            ProviderCommandExecutionError::DescriptorExecutionUnavailable {
                path: path.clone(),
                source,
            }
        })?;
        if !descriptor_metadata.is_file() {
            return Err(ProviderCommandExecutionError::DescriptorIdentityMismatch { path });
        }
        Ok(path)
    }

    #[cfg(target_os = "macos")]
    fn execution_path(&self, pin: &ProviderPin) -> Result<PathBuf, ProviderCommandExecutionError> {
        let (current, _) = validate_executable(&self.path, pin)?;
        let open_metadata = self
            .file
            .metadata()
            .map_err(|source| ProviderExecutableError::Io {
                operation: "inspect open descriptor",
                path: self.path.clone(),
                source,
            })?;
        let current_metadata =
            current
                .metadata()
                .map_err(|source| ProviderExecutableError::Io {
                    operation: "inspect immediate execution path",
                    path: self.path.clone(),
                    source,
                })?;
        if !same_file(&open_metadata, &current_metadata) {
            return Err(ProviderCommandExecutionError::PathIdentityMismatch {
                path: self.path.clone(),
            });
        }
        Ok(self.path.clone())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn execution_path(&self, _pin: &ProviderPin) -> Result<PathBuf, ProviderCommandExecutionError> {
        Err(
            ProviderCommandExecutionError::DescriptorExecutionUnsupported {
                operating_system: std::env::consts::OS,
            },
        )
    }

    fn validate_open(&self, pin: &ProviderPin) -> Result<(), ProviderExecutableError> {
        let metadata = self
            .file
            .metadata()
            .map_err(|source| ProviderExecutableError::Io {
                operation: "inspect open descriptor",
                path: self.path.clone(),
                source,
            })?;
        if !metadata.is_file() {
            return Err(ProviderExecutableError::NotRegularFile {
                path: self.path.clone(),
            });
        }
        if !is_executable(&metadata) {
            return Err(ProviderExecutableError::NotExecutable {
                path: self.path.clone(),
            });
        }
        let found = open_file_sha256(&self.file, &self.path)?;
        if found != pin.executable_sha256() {
            return Err(ProviderExecutableError::DigestMismatch {
                path: self.path.clone(),
                expected: pin.executable_sha256().to_string(),
                found,
            });
        }
        Ok(())
    }
}

#[derive(Debug)]
struct StagedSourceArchives {
    directory: Option<tempfile::TempDir>,
    directory_file: File,
    path: PathBuf,
    files: BTreeMap<String, StagedSourceFile>,
}

#[derive(Debug)]
struct StagedSourceFile {
    path: PathBuf,
    file: File,
    sha256: String,
}

#[derive(Debug)]
struct BoundWorkingDirectory {
    path: PathBuf,
    file: File,
}

impl BoundWorkingDirectory {
    fn open(path: PathBuf) -> Result<Self, ProviderPlanError> {
        let requested = path;
        let path =
            fs::canonicalize(&requested).map_err(|source| ProviderPlanError::WorkingDirectory {
                path: requested,
                source,
            })?;
        let file = File::open(&path).map_err(|source| ProviderPlanError::WorkingDirectory {
            path: path.clone(),
            source,
        })?;
        let bound = Self { path, file };
        bound
            .validate_identity()
            .map_err(|source| ProviderPlanError::WorkingDirectory {
                path: bound.path.clone(),
                source,
            })?;
        Ok(bound)
    }

    fn validate(&self) -> Result<(), ProviderCommandExecutionError> {
        self.validate_identity().map_err(|source| {
            ProviderCommandExecutionError::WorkingDirectoryChanged {
                path: self.path.clone(),
                source,
            }
        })
    }

    #[cfg(target_os = "linux")]
    fn execution_path(&self) -> Result<PathBuf, ProviderCommandExecutionError> {
        use std::os::fd::AsRawFd;

        let path = Path::new("/proc/self/fd").join(self.file.as_raw_fd().to_string());
        let descriptor = fs::metadata(&path).map_err(|source| {
            ProviderCommandExecutionError::WorkingDirectoryChanged {
                path: self.path.clone(),
                source,
            }
        })?;
        let retained = self.file.metadata().map_err(|source| {
            ProviderCommandExecutionError::WorkingDirectoryChanged {
                path: self.path.clone(),
                source,
            }
        })?;
        if !descriptor.is_dir() || !same_file(&descriptor, &retained) {
            return Err(ProviderCommandExecutionError::WorkingDirectoryChanged {
                path: self.path.clone(),
                source: io::Error::other(
                    "descriptor path no longer names the bound working directory",
                ),
            });
        }
        Ok(path)
    }

    #[cfg(not(target_os = "linux"))]
    fn execution_path(&self) -> Result<PathBuf, ProviderCommandExecutionError> {
        self.validate()?;
        Ok(self.path.clone())
    }

    fn validate_identity(&self) -> io::Result<()> {
        let opened = self.file.metadata()?;
        let current = fs::symlink_metadata(&self.path)?;
        if !opened.is_dir()
            || current.file_type().is_symlink()
            || !current.is_dir()
            || !same_file(&opened, &current)
        {
            return Err(io::Error::other(
                "path no longer names the bound working directory",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct StagedCraftManifest {
    path: PathBuf,
    file: File,
    sha256: String,
    execution_directory: Option<tempfile::TempDir>,
    execution_directory_file: File,
    execution_path: PathBuf,
    execution_file: File,
}

impl StagedCraftManifest {
    fn validate(&self) -> Result<(), ProviderCommandExecutionError> {
        self.validate_identity().map_err(|source| {
            ProviderCommandExecutionError::CraftManifestChanged {
                path: self.path.clone(),
                source,
            }
        })
    }

    fn validate_identity(&self) -> io::Result<()> {
        validate_staged_file(&self.path, &self.file, &self.sha256)?;
        validate_private_directory(
            &self.execution_directory_file,
            self.execution_path
                .parent()
                .expect("private craft manifest has a parent"),
        )?;
        validate_staged_file(&self.execution_path, &self.execution_file, &self.sha256)
    }

    fn execution_path(&self) -> Result<PathBuf, ProviderCommandExecutionError> {
        self.validate()?;
        Ok(private_child_path(
            &self.execution_directory_file,
            &self.execution_path,
        ))
    }
}

impl StagedSourceArchives {
    fn locations(&self) -> Result<BTreeMap<String, String>, ProviderPlanError> {
        self.files
            .iter()
            .map(|(name, file)| {
                file_url(&private_child_path(&self.directory_file, &file.path))
                    .map(|location| (name.clone(), location))
            })
            .collect()
    }

    fn validate(&self) -> Result<(), ProviderCommandExecutionError> {
        validate_private_directory(&self.directory_file, &self.path).map_err(|source| {
            ProviderCommandExecutionError::SourceArchiveChanged {
                path: self.path.clone(),
                source,
            }
        })?;
        for file in self.files.values() {
            validate_staged_file(&file.path, &file.file, &file.sha256).map_err(|source| {
                ProviderCommandExecutionError::SourceArchiveChanged {
                    path: file.path.clone(),
                    source,
                }
            })?;
        }
        Ok(())
    }
}

fn validate_staged_file(path: &Path, file: &File, expected_sha256: &str) -> io::Result<()> {
    let opened = file.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if !opened.is_file()
        || current.file_type().is_symlink()
        || !current.is_file()
        || !same_file(&opened, &current)
        || !has_single_link(&opened)
        || !has_single_link(&current)
    {
        return Err(io::Error::other("path no longer names the staged file"));
    }
    if open_regular_file_sha256(file)? != expected_sha256 {
        return Err(io::Error::other("staged file bytes changed"));
    }
    Ok(())
}

fn validate_private_directory(directory: &File, path: &Path) -> io::Result<()> {
    let opened = directory.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if !opened.is_dir()
        || current.file_type().is_symlink()
        || !current.is_dir()
        || !same_file(&opened, &current)
    {
        return Err(io::Error::other(
            "path no longer names the private staging directory",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn private_child_path(directory: &File, child: &Path) -> PathBuf {
    use std::os::fd::AsRawFd;

    Path::new("/proc/self/fd")
        .join(directory.as_raw_fd().to_string())
        .join(child.file_name().expect("private child has a file name"))
}

#[cfg(not(target_os = "linux"))]
fn private_child_path(_directory: &File, child: &Path) -> PathBuf {
    child.to_path_buf()
}

impl Drop for StagedProviderExecutable {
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

impl Drop for StagedSourceArchives {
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

impl Drop for StagedCraftManifest {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(directory) = &self.execution_directory {
            use std::os::unix::fs::PermissionsExt;

            let _ = fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700));
        }

        if let Some(directory) = self.execution_directory.take() {
            let _ = directory.close();
        }
    }
}

impl StaticPhpCliProvider {
    /// Validates and opens one pinned Static PHP CLI executable.
    pub fn open(
        executable: impl AsRef<Path>,
        pin: ProviderPin,
    ) -> Result<Self, ProviderExecutableError> {
        let execution_target = static_php_cli_execution_target()?;
        if pin.provider() != STATIC_PHP_CLI_PROVIDER {
            return Err(ProviderExecutableError::UnexpectedProvider {
                expected: STATIC_PHP_CLI_PROVIDER,
                found: pin.provider().to_string(),
            });
        }
        if pin.execution_target() != &execution_target {
            return Err(ProviderExecutableError::HostTargetMismatch {
                expected: pin.execution_target().triple().to_string(),
                found: execution_target.triple().to_string(),
            });
        }

        let executable = stage_executable(executable.as_ref(), &pin)?;
        Ok(Self {
            executable: Arc::new(executable),
            pin,
            execution_target,
        })
    }

    /// Returns the canonical executable path validated by [`Self::open`].
    pub fn executable(&self) -> &Path {
        &self.executable.path
    }

    /// Returns the immutable provider identity.
    pub fn pin(&self) -> &ProviderPin {
        &self.pin
    }

    /// Revalidates the provider bytes before a plan is handed to an executor.
    pub fn validate(&self) -> Result<(), ProviderExecutableError> {
        validate_executable(&self.executable.path, &self.pin).map(|_| ())
    }

    /// Plans installation of one provider build prerequisite.
    pub fn install_package_plan(
        &self,
        working_directory: impl Into<PathBuf>,
        package: &str,
    ) -> Result<ProviderCommandPlan, ProviderPlanError> {
        self.validate()?;
        validate_provider_name(package)?;
        self.command_plan(
            working_directory.into(),
            vec![
                OsString::from("install-pkg"),
                OsString::from("--no-interaction"),
                OsString::from("--"),
                OsString::from(package),
            ],
            None,
        )
    }

    /// Plans provider capability discovery into one caller-owned JSON file.
    pub fn capabilities_plan(
        &self,
        working_directory: impl Into<PathBuf>,
        output: impl Into<PathBuf>,
    ) -> Result<ProviderCommandPlan, ProviderPlanError> {
        self.validate()?;
        let working_directory = Arc::new(BoundWorkingDirectory::open(working_directory.into())?);
        let output = absolute_from(&working_directory.path, output.into());
        self.command_plan_bound(
            working_directory,
            vec![
                OsString::from("dev:dump-capabilities"),
                OsString::from("--no-interaction"),
                OsString::from("--quiet"),
                output.into_os_string(),
            ],
            None,
            None,
        )
    }

    /// Plans complete license export for the exact artifacts in a build lock.
    pub fn license_plan(
        &self,
        build_lock: &RuntimeBuildLock,
        working_directory: impl Into<PathBuf>,
        output_directory: impl Into<PathBuf>,
    ) -> Result<ProviderCommandPlan, ProviderPlanError> {
        self.validate()?;
        if build_lock.provider() != self.pin() {
            return Err(ProviderPlanError::BuildLockProviderMismatch);
        }
        let artifacts = build_lock
            .artifacts()
            .iter()
            .map(|artifact| artifact.name())
            .collect::<Vec<_>>()
            .join(",");
        let working_directory = Arc::new(BoundWorkingDirectory::open(working_directory.into())?);
        let output_directory = absolute_from(&working_directory.path, output_directory.into());
        self.command_plan_bound(
            working_directory,
            vec![
                OsString::from("dump-license"),
                OsString::from(artifacts),
                OsString::from("--no-interaction"),
                OsString::from("--dump-dir"),
                output_directory.into_os_string(),
            ],
            None,
            None,
        )
    }

    /// Builds a deterministic craft manifest and shell-free invocation from a recipe.
    pub fn plan(
        &self,
        recipe: &RuntimeRecipe,
        working_directory: impl Into<PathBuf>,
        craft_path: impl Into<PathBuf>,
    ) -> Result<StaticPhpCliBuildPlan, ProviderPlanError> {
        self.validate()?;
        self.validate_recipe_target(recipe)?;
        if !recipe.source_overrides().is_empty() {
            return Err(ProviderPlanError::SourceOverridesRequireStaging {
                count: recipe.source_overrides().len(),
            });
        }

        self.build_plan(recipe, working_directory, craft_path, None, BTreeMap::new())
    }

    /// Builds a plan after copying and validating every digest-pinned source override.
    pub fn plan_with_source_archives(
        &self,
        recipe: &RuntimeRecipe,
        working_directory: impl Into<PathBuf>,
        craft_path: impl Into<PathBuf>,
        archives: &BTreeMap<String, PathBuf>,
    ) -> Result<StaticPhpCliBuildPlan, ProviderPlanError> {
        self.validate()?;
        self.validate_recipe_target(recipe)?;
        let (lease, locations) = stage_source_archives(recipe, archives)?;
        self.build_plan(
            recipe,
            working_directory,
            craft_path,
            Some(Arc::new(lease)),
            locations,
        )
    }

    /// Builds an execution plan from every artifact pinned by an existing lock.
    ///
    /// The supplied files are copied into private staging, verified against the
    /// lock, and passed to Static PHP CLI as local provider overrides.
    pub fn replay_plan(
        &self,
        recipe: &RuntimeRecipe,
        build_lock: &RuntimeBuildLock,
        working_directory: impl Into<PathBuf>,
        craft_path: impl Into<PathBuf>,
        artifacts: &BTreeMap<String, PathBuf>,
    ) -> Result<StaticPhpCliBuildPlan, ProviderPlanError> {
        self.validate()?;
        self.validate_recipe_target(recipe)?;
        build_lock
            .validate_recipe(recipe)
            .map_err(ProviderPlanError::ReplayRecipe)?;
        if build_lock.provider() != self.pin() {
            return Err(ProviderPlanError::BuildLockProviderMismatch);
        }
        let (lease, locations) = stage_locked_artifacts(build_lock, artifacts)?;
        self.build_plan(
            recipe,
            working_directory,
            craft_path,
            Some(Arc::new(lease)),
            locations,
        )
    }

    /// Validates replay output against the exact artifact resolution in a lock.
    pub fn validate_replay(
        &self,
        recipe: &RuntimeRecipe,
        expected: &RuntimeBuildLock,
        output: StaticPhpCliOutput,
    ) -> Result<RuntimeBuildLock, ProviderOutputError> {
        let found = self.build_lock(recipe, output)?;
        if !replay_matches(expected, &found) {
            return Err(ProviderOutputError::ReplayMismatch);
        }
        Ok(expected.clone())
    }

    fn build_plan(
        &self,
        recipe: &RuntimeRecipe,
        working_directory: impl Into<PathBuf>,
        craft_path: impl Into<PathBuf>,
        source_lease: Option<Arc<StagedSourceArchives>>,
        source_locations: BTreeMap<String, String>,
    ) -> Result<StaticPhpCliBuildPlan, ProviderPlanError> {
        let working_directory = Arc::new(BoundWorkingDirectory::open(working_directory.into())?);
        let craft = render_craft(recipe, &source_locations);
        let craft_manifest = Arc::new(stage_craft_manifest(
            &working_directory,
            craft_path.into(),
            craft.as_bytes(),
        )?);
        let craft_path = craft_manifest.path.clone();
        let command = self.command_plan_bound(
            working_directory,
            vec![
                OsString::from("craft"),
                OsString::from("--no-interaction"),
                craft_path.as_os_str().to_owned(),
            ],
            source_lease,
            Some(Arc::clone(&craft_manifest)),
        )?;
        Ok(StaticPhpCliBuildPlan {
            craft,
            craft_path,
            command,
            source_locations,
        })
    }

    /// Validates provider output identities and binds them into a build lock.
    pub fn build_lock(
        &self,
        recipe: &RuntimeRecipe,
        output: StaticPhpCliOutput,
    ) -> Result<RuntimeBuildLock, ProviderOutputError> {
        self.validate().map_err(ProviderPlanError::Executable)?;
        self.validate_recipe_target(recipe)?;
        source_build_lock(recipe, output, self.pin.clone())
    }

    fn validate_recipe_target(&self, recipe: &RuntimeRecipe) -> Result<(), ProviderPlanError> {
        let expected =
            runtime_target_for_execution(self.execution_target.triple()).ok_or_else(|| {
                ProviderPlanError::RecipeTargetMismatch {
                    expected: self.execution_target.triple().to_string(),
                    found: recipe.target().triple().to_string(),
                }
            })?;
        if recipe.target().triple() != expected {
            return Err(ProviderPlanError::RecipeTargetMismatch {
                expected: expected.to_string(),
                found: recipe.target().triple().to_string(),
            });
        }
        Ok(())
    }

    fn command_plan(
        &self,
        working_directory: PathBuf,
        arguments: Vec<OsString>,
        source_lease: Option<Arc<StagedSourceArchives>>,
    ) -> Result<ProviderCommandPlan, ProviderPlanError> {
        let working_directory = Arc::new(BoundWorkingDirectory::open(working_directory)?);
        self.command_plan_bound(working_directory, arguments, source_lease, None)
    }

    fn command_plan_bound(
        &self,
        working_directory: Arc<BoundWorkingDirectory>,
        arguments: Vec<OsString>,
        source_lease: Option<Arc<StagedSourceArchives>>,
        craft_manifest: Option<Arc<StagedCraftManifest>>,
    ) -> Result<ProviderCommandPlan, ProviderPlanError> {
        let buildroot = working_directory.path.join("buildroot");
        let runtime_target = runtime_target_for_execution(self.execution_target.triple())
            .ok_or_else(|| ProviderPlanError::UnsupportedBuildTarget {
                found: self.execution_target.triple().to_string(),
            })?;
        let runtime_target = RuntimeTargetTriple::new(runtime_target).map_err(|_| {
            ProviderPlanError::UnsupportedBuildTarget {
                found: runtime_target.to_string(),
            }
        })?;
        let spc_target = static_php_cli_build_target(&runtime_target)?;
        let environment = BTreeMap::from([
            (
                OsString::from("CMAKE_PREFIX_PATH"),
                buildroot.as_os_str().to_owned(),
            ),
            (
                OsString::from("PKG_CONFIG_PATH"),
                buildroot.join("lib/pkgconfig").into_os_string(),
            ),
            (OsString::from("SPC_TARGET"), OsString::from(spc_target)),
        ]);
        Ok(ProviderCommandPlan {
            executable: self.executable.path.clone(),
            _executable_lease: Arc::clone(&self.executable),
            source_lease,
            craft_manifest,
            provider: self.pin.clone(),
            current_directory: working_directory.path.clone(),
            working_directory,
            arguments,
            environment,
        })
    }
}

fn reviewed_upstream_version(version: &str) -> &str {
    version
        .split_once('+')
        .map_or(version, |(upstream, _)| upstream)
}

fn replay_matches(expected: &RuntimeBuildLock, found: &RuntimeBuildLock) -> bool {
    expected.recipe_sha256() == found.recipe_sha256()
        && expected.provider() == found.provider()
        && replay_extensions_match(expected.resolved_extensions(), found.resolved_extensions())
        && expected.artifacts().len() == found.artifacts().len()
        && expected
            .artifacts()
            .iter()
            .zip(found.artifacts())
            .all(|(expected, found)| replay_artifact_matches(expected, found))
}

/// Compares two extension closures by identity.
///
/// A replay builds from locally staged copies of the locked artifacts, so the
/// locations, the cache-recorded versions, and (for directory artifacts) the
/// digest representation of a third-party extension's artifact differ from the
/// original. The artifact list is matched separately by
/// [`replay_artifact_matches`]; here only the name, sources, origin, and whether
/// the extension has an artifact must agree.
fn replay_extensions_match(expected: &BuiltExtensions, found: &BuiltExtensions) -> bool {
    expected.len() == found.len()
        && expected.iter().zip(found).all(|(expected, found)| {
            expected.name() == found.name()
                && expected.sources() == found.sources()
                && expected.origin() == found.origin()
                && expected.artifact().is_some() == found.artifact().is_some()
        })
}

fn replay_artifact_matches(expected: &ResolvedArtifact, found: &ResolvedArtifact) -> bool {
    if expected.name() != found.name() || expected.kind() != found.kind() {
        return false;
    }
    match (expected.representation(), found.representation()) {
        (ResolvedArtifactRepresentation::File, ResolvedArtifactRepresentation::File) => {
            expected.sha256() == found.sha256()
        }
        (ResolvedArtifactRepresentation::Directory, ResolvedArtifactRepresentation::Directory) => {
            expected.sha256() == found.sha256() && expected.replay_sha256() == found.replay_sha256()
        }
        (ResolvedArtifactRepresentation::Directory, ResolvedArtifactRepresentation::File) => {
            expected.replay_sha256() == Some(found.sha256())
        }
        (ResolvedArtifactRepresentation::File, ResolvedArtifactRepresentation::Directory) => false,
    }
}

const fn runtime_target_for_execution(execution_target: &str) -> Option<&'static str> {
    match execution_target.as_bytes() {
        b"aarch64-apple-darwin" => Some("aarch64-apple-darwin"),
        b"x86_64-apple-darwin" => Some("x86_64-apple-darwin"),
        b"aarch64-unknown-linux-gnu" | b"aarch64-unknown-linux-musl" => {
            Some("aarch64-unknown-linux-musl")
        }
        b"x86_64-unknown-linux-gnu" | b"x86_64-unknown-linux-musl" => {
            Some("x86_64-unknown-linux-musl")
        }
        _ => None,
    }
}

fn static_php_cli_build_target(
    target: &RuntimeTargetTriple,
) -> Result<&'static str, ProviderPlanError> {
    match target.triple() {
        "aarch64-apple-darwin" | "x86_64-apple-darwin" => Ok("native-macos"),
        "aarch64-unknown-linux-musl" => Ok("aarch64-linux-musl"),
        "x86_64-unknown-linux-musl" => Ok("x86_64-linux-musl"),
        found => Err(ProviderPlanError::UnsupportedBuildTarget {
            found: found.to_string(),
        }),
    }
}

fn absolute_from(parent: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        parent.join(path)
    }
}

fn stage_craft_manifest(
    working_directory: &BoundWorkingDirectory,
    requested_path: PathBuf,
    contents: &[u8],
) -> Result<StagedCraftManifest, ProviderPlanError> {
    working_directory.validate_identity().map_err(|source| {
        ProviderPlanError::WorkingDirectory {
            path: working_directory.path.clone(),
            source,
        }
    })?;
    let requested_path = if requested_path.is_absolute() {
        requested_path
    } else {
        working_directory.path.join(requested_path)
    };
    let file_name = requested_path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ProviderPlanError::CraftManifestIo {
            operation: "resolve craft manifest name",
            path: requested_path.clone(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "craft manifest path has no file name",
            ),
        })?;
    let parent = requested_path
        .parent()
        .unwrap_or(working_directory.path.as_path());
    fs::create_dir_all(parent).map_err(|source| ProviderPlanError::CraftManifestIo {
        operation: "create craft manifest parent directory",
        path: parent.to_path_buf(),
        source,
    })?;
    let parent = fs::canonicalize(parent).map_err(|source| ProviderPlanError::CraftManifestIo {
        operation: "resolve craft manifest parent directory",
        path: parent.to_path_buf(),
        source,
    })?;
    working_directory.validate_identity().map_err(|source| {
        ProviderPlanError::WorkingDirectory {
            path: working_directory.path.clone(),
            source,
        }
    })?;

    let path = parent.join(file_name);
    let mut staged = tempfile::Builder::new()
        .prefix(".ripht-craft-")
        .tempfile_in(&parent)
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "create staged craft manifest",
            path: parent.clone(),
            source,
        })?;
    io::Write::write_all(staged.as_file_mut(), contents).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "write staged craft manifest",
            path: path.clone(),
            source,
        }
    })?;
    staged
        .as_file()
        .sync_all()
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "sync staged craft manifest",
            path: path.clone(),
            source,
        })?;
    let file = staged
        .persist(&path)
        .map_err(|error| ProviderPlanError::CraftManifestIo {
            operation: "publish staged craft manifest",
            path: path.clone(),
            source: error.error,
        })?;
    File::open(&parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "sync craft manifest parent directory",
            path: parent,
            source,
        })?;
    let execution_directory = tempfile::Builder::new()
        .prefix("ripht-provider-craft-")
        .tempdir()
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "create private craft directory",
            path: std::env::temp_dir(),
            source,
        })?;
    let execution_path = execution_directory.path().join(file_name);
    let mut execution_options = OpenOptions::new();
    execution_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        execution_options.mode(0o400);
    }
    let mut execution_output = execution_options.open(&execution_path).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "create private craft manifest",
            path: execution_path.clone(),
            source,
        }
    })?;
    io::Write::write_all(&mut execution_output, contents).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "write private craft manifest",
            path: execution_path.clone(),
            source,
        }
    })?;
    execution_output
        .sync_all()
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "sync private craft manifest",
            path: execution_path.clone(),
            source,
        })?;
    set_private_input_permissions(&execution_path, execution_directory.path())?;
    let execution_directory_file = File::open(execution_directory.path()).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "open private craft directory",
            path: execution_directory.path().to_path_buf(),
            source,
        }
    })?;
    crate::exec_descriptor::inherit_across_exec(&execution_directory_file).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "make private craft directory inheritable",
            path: execution_directory.path().to_path_buf(),
            source,
        }
    })?;
    execution_directory_file
        .sync_all()
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "sync private craft directory",
            path: execution_directory.path().to_path_buf(),
            source,
        })?;
    let execution_file =
        File::open(&execution_path).map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "open private craft manifest",
            path: execution_path.clone(),
            source,
        })?;
    let manifest = StagedCraftManifest {
        path,
        file,
        sha256: format!("{:x}", Sha256::digest(contents)),
        execution_directory: Some(execution_directory),
        execution_directory_file,
        execution_path,
        execution_file,
    };
    manifest
        .validate_identity()
        .map_err(|source| ProviderPlanError::CraftManifestIo {
            operation: "validate staged craft manifest",
            path: manifest.path.clone(),
            source,
        })?;
    working_directory.validate_identity().map_err(|source| {
        ProviderPlanError::WorkingDirectory {
            path: working_directory.path.clone(),
            source,
        }
    })?;
    Ok(manifest)
}

#[cfg(unix)]
fn set_private_input_permissions(path: &Path, directory: &Path) -> Result<(), ProviderPlanError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o400)).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "make private input read-only",
            path: path.to_path_buf(),
            source,
        }
    })?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o500)).map_err(|source| {
        ProviderPlanError::CraftManifestIo {
            operation: "seal private input directory",
            path: directory.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_private_input_permissions(_path: &Path, _directory: &Path) -> Result<(), ProviderPlanError> {
    Ok(())
}

#[cfg(unix)]
fn open_regular_file_sha256(file: &File) -> io::Result<String> {
    use std::os::unix::fs::FileExt;

    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut offset = 0_u64;
    loop {
        let read = file.read_at(&mut buffer, offset)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        offset = offset
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::other("file length overflow"))?;
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(not(unix))]
fn open_regular_file_sha256(file: &File) -> io::Result<String> {
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(unix)]
fn has_single_link(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    metadata.nlink() == 1
}

#[cfg(not(unix))]
fn has_single_link(_metadata: &fs::Metadata) -> bool {
    true
}

fn validate_provider_name(value: &str) -> Result<(), ProviderPlanError> {
    if value.is_empty()
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'+' | b'-' | b'.' | b'_')
        })
    {
        return Err(ProviderPlanError::InvalidProviderName {
            value: value.to_string(),
        });
    }
    Ok(())
}

fn check_source_archive_names(
    recipe: &RuntimeRecipe,
    archives: &BTreeMap<String, PathBuf>,
) -> Result<(), ProviderPlanError> {
    if let Some(name) = recipe
        .source_overrides()
        .keys()
        .find(|name| !archives.contains_key(*name))
    {
        return Err(ProviderPlanError::MissingSourceArchive { name: name.clone() });
    }
    if let Some(name) = archives
        .keys()
        .find(|name| !recipe.source_overrides().contains_key(*name))
    {
        return Err(ProviderPlanError::UnexpectedSourceArchive { name: name.clone() });
    }
    Ok(())
}

fn stage_source_archives(
    recipe: &RuntimeRecipe,
    archives: &BTreeMap<String, PathBuf>,
) -> Result<(StagedSourceArchives, BTreeMap<String, String>), ProviderPlanError> {
    check_source_archive_names(recipe, archives)?;

    let directory = tempfile::Builder::new()
        .prefix("ripht-provider-sources-")
        .tempdir()
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "create private source staging directory",
            path: std::env::temp_dir(),
            source,
        })?;
    let mut staged_paths = BTreeMap::new();
    for (name, source) in recipe.source_overrides() {
        let path = archives
            .get(name)
            .expect("source archive presence was validated above");
        let suffix = source_archive_suffix(source.location()).ok_or_else(|| {
            ProviderPlanError::UnsupportedSourceArchiveFormat {
                name: name.clone(),
                location: source.location().to_string(),
            }
        })?;
        let staged = directory.path().join(format!("{name}{suffix}"));
        stage_source_archive(path, &staged, name, source.sha256())?;
        staged_paths.insert(name.clone(), staged);
    }

    let lease = bind_staged_sources(directory, staged_paths)?;
    let locations = lease.locations()?;
    Ok((lease, locations))
}

fn source_archive_suffix(location: &str) -> Option<&'static str> {
    let path = location.split(['?', '#']).next().unwrap_or(location);
    [
        ".tar.bz2", ".tar.gz", ".tar.xz", ".tar.zst", ".tbz2", ".tgz", ".txz", ".zip",
    ]
    .into_iter()
    .find(|suffix| path.ends_with(suffix))
}

fn stage_locked_artifacts(
    build_lock: &RuntimeBuildLock,
    artifacts: &BTreeMap<String, PathBuf>,
) -> Result<(StagedSourceArchives, BTreeMap<String, String>), ProviderPlanError> {
    if let Some(artifact) = build_lock
        .artifacts()
        .iter()
        .find(|artifact| !artifacts.contains_key(artifact.name()))
    {
        return Err(ProviderPlanError::MissingReplayArtifact {
            name: artifact.name().to_string(),
        });
    }
    if let Some(name) = artifacts.keys().find(|name| {
        !build_lock
            .artifacts()
            .iter()
            .any(|artifact| artifact.name() == name.as_str())
    }) {
        return Err(ProviderPlanError::UnexpectedReplayArtifact { name: name.clone() });
    }

    let directory = tempfile::Builder::new()
        .prefix("ripht-provider-replay-")
        .tempdir()
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "create private replay staging directory",
            path: std::env::temp_dir(),
            source,
        })?;
    let staging =
        Dir::open_ambient_dir(directory.path(), ambient_authority()).map_err(|source| {
            ProviderPlanError::SourceIo {
                operation: "open private replay staging directory",
                path: directory.path().to_path_buf(),
                source,
            }
        })?;
    let mut staged_paths = BTreeMap::new();
    for artifact in build_lock.artifacts() {
        let source = artifacts
            .get(artifact.name())
            .expect("locked artifact presence was validated above");
        let extension = match artifact.representation() {
            ResolvedArtifactRepresentation::File => "archive",
            ResolvedArtifactRepresentation::Directory => "tar",
        };
        let staged_name = format!("{}.{extension}", artifact.name());
        let staged = directory.path().join(&staged_name);
        let mut destination = create_staged_replay_file(&staging, &staged_name, &staged)?;
        match artifact.representation() {
            ResolvedArtifactRepresentation::File => {
                let found = stage_regular_replay_file(source, &mut destination)
                    .map_err(ProviderPlanError::ReplayArtifactRead)?;
                if found != artifact.sha256() {
                    return Err(ProviderPlanError::ReplayArtifactDigestMismatch {
                        name: artifact.name().to_string(),
                        expected: artifact.sha256().to_string(),
                        found,
                    });
                }
            }
            ResolvedArtifactRepresentation::Directory => {
                let found = stage_directory_replay_archive(source, &mut destination)
                    .map_err(ProviderPlanError::ReplayArtifactRead)?;
                let expected_replay = artifact
                    .replay_sha256()
                    .expect("validated directory artifacts always declare a replay archive digest");
                if found.tree_sha256 != artifact.sha256() || found.replay_sha256 != expected_replay
                {
                    return Err(ProviderPlanError::ReplayDirectoryDigestMismatch {
                        name: artifact.name().to_string(),
                        expected_tree: artifact.sha256().to_string(),
                        found_tree: found.tree_sha256,
                        expected_replay: expected_replay.to_string(),
                        found_replay: found.replay_sha256,
                    });
                }
            }
        }
        destination
            .sync_all()
            .map_err(|source| ProviderPlanError::SourceIo {
                operation: "sync staged replay artifact",
                path: staged.clone(),
                source,
            })?;
        staged_paths.insert(artifact.name().to_string(), staged);
    }
    let lease = bind_staged_sources(directory, staged_paths)?;
    let locations = lease.locations()?;
    Ok((lease, locations))
}

fn bind_staged_sources(
    directory: tempfile::TempDir,
    staged_paths: BTreeMap<String, PathBuf>,
) -> Result<StagedSourceArchives, ProviderPlanError> {
    let paths = staged_paths.values().cloned().collect::<Vec<_>>();
    set_source_staging_permissions(directory.path(), &paths)?;
    let directory_file =
        File::open(directory.path()).map_err(|source| ProviderPlanError::SourceIo {
            operation: "open private source staging directory",
            path: directory.path().to_path_buf(),
            source,
        })?;
    crate::exec_descriptor::inherit_across_exec(&directory_file).map_err(|source| {
        ProviderPlanError::SourceIo {
            operation: "make private source directory inheritable",
            path: directory.path().to_path_buf(),
            source,
        }
    })?;
    directory_file
        .sync_all()
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "sync private source staging directory",
            path: directory.path().to_path_buf(),
            source,
        })?;

    let files = staged_paths
        .into_iter()
        .map(|(name, path)| {
            let file = File::open(&path).map_err(|source| ProviderPlanError::SourceIo {
                operation: "open private staged source",
                path: path.clone(),
                source,
            })?;
            let sha256 =
                open_regular_file_sha256(&file).map_err(|source| ProviderPlanError::SourceIo {
                    operation: "hash private staged source",
                    path: path.clone(),
                    source,
                })?;
            validate_staged_file(&path, &file, &sha256).map_err(|source| {
                ProviderPlanError::SourceIo {
                    operation: "validate private staged source",
                    path: path.clone(),
                    source,
                }
            })?;
            Ok((name, StagedSourceFile { path, file, sha256 }))
        })
        .collect::<Result<_, ProviderPlanError>>()?;

    Ok(StagedSourceArchives {
        path: directory.path().to_path_buf(),
        directory: Some(directory),
        directory_file,
        files,
    })
}

fn create_staged_replay_file(
    staging: &Dir,
    name: &str,
    path: &Path,
) -> Result<File, ProviderPlanError> {
    let mut options = CapOpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    staging
        .open_with(OsStr::new(name), &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "create staged replay artifact",
            path: path.to_path_buf(),
            source,
        })
}

fn stage_source_archive(
    source_path: &Path,
    staged_path: &Path,
    name: &str,
    expected_sha256: &str,
) -> Result<(), ProviderPlanError> {
    let metadata =
        fs::symlink_metadata(source_path).map_err(|source| ProviderPlanError::SourceIo {
            operation: "inspect source archive",
            path: source_path.to_path_buf(),
            source,
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ProviderPlanError::UnsafeSourceArchive {
            name: name.to_string(),
            path: source_path.to_path_buf(),
        });
    }
    let canonical =
        fs::canonicalize(source_path).map_err(|source| ProviderPlanError::SourceIo {
            operation: "resolve source archive",
            path: source_path.to_path_buf(),
            source,
        })?;
    let mut source_file = File::open(&canonical).map_err(|source| ProviderPlanError::SourceIo {
        operation: "open source archive",
        path: canonical.clone(),
        source,
    })?;
    let opened = source_file
        .metadata()
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "inspect opened source archive",
            path: canonical.clone(),
            source,
        })?;
    if !same_file(&opened, &metadata) {
        return Err(ProviderPlanError::SourceArchiveChanged {
            name: name.to_string(),
            path: canonical,
        });
    }

    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged_path)
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "create staged source archive",
            path: staged_path.to_path_buf(),
            source,
        })?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = io::Read::read(&mut source_file, &mut buffer).map_err(|source| {
            ProviderPlanError::SourceIo {
                operation: "read source archive",
                path: canonical.clone(),
                source,
            }
        })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        io::Write::write_all(&mut destination, &buffer[..read]).map_err(|source| {
            ProviderPlanError::SourceIo {
                operation: "write staged source archive",
                path: staged_path.to_path_buf(),
                source,
            }
        })?;
    }
    let found = format!("{:x}", digest.finalize());
    if found != expected_sha256 {
        return Err(ProviderPlanError::SourceArchiveDigestMismatch {
            name: name.to_string(),
            expected: expected_sha256.to_string(),
            found,
        });
    }
    destination
        .sync_all()
        .map_err(|source| ProviderPlanError::SourceIo {
            operation: "sync staged source archive",
            path: staged_path.to_path_buf(),
            source,
        })?;
    let current =
        fs::symlink_metadata(source_path).map_err(|source| ProviderPlanError::SourceIo {
            operation: "reinspect source archive",
            path: source_path.to_path_buf(),
            source,
        })?;
    if current.file_type().is_symlink() || !current.is_file() || !same_file(&opened, &current) {
        return Err(ProviderPlanError::SourceArchiveChanged {
            name: name.to_string(),
            path: source_path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn set_source_staging_permissions(
    directory: &Path,
    staged_paths: &[PathBuf],
) -> Result<(), ProviderPlanError> {
    use std::os::unix::fs::PermissionsExt;

    for path in staged_paths {
        fs::set_permissions(path, fs::Permissions::from_mode(0o400)).map_err(|source| {
            ProviderPlanError::SourceIo {
                operation: "make staged source archive immutable",
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    fs::set_permissions(directory, fs::Permissions::from_mode(0o500)).map_err(|source| {
        ProviderPlanError::SourceIo {
            operation: "make source staging directory immutable",
            path: directory.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_source_staging_permissions(
    _directory: &Path,
    _staged_paths: &[PathBuf],
) -> Result<(), ProviderPlanError> {
    Ok(())
}

fn file_url(path: &Path) -> Result<String, ProviderPlanError> {
    let value = path
        .to_str()
        .ok_or_else(|| ProviderPlanError::NonUtf8SourcePath {
            path: path.to_path_buf(),
        })?;
    let mut encoded = String::from("file://");
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    Ok(encoded)
}

/// Returns the Static PHP CLI execution target for this compiled host.
///
/// Linux provider execution follows the binary's compiled libc environment;
/// a reviewed provider's runtime targets musl.
pub fn static_php_cli_execution_target() -> Result<RuntimeTargetTriple, ProviderExecutableError> {
    let triple = match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        std::env::consts::FAMILY,
        compiled_target_environment(),
    ) {
        ("aarch64", "macos", _, _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _, _) => "x86_64-apple-darwin",
        ("aarch64", "linux", _, "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", _, "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _, _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _, _) => "x86_64-unknown-linux-gnu",
        (architecture, operating_system, family, environment) => {
            return Err(ProviderExecutableError::UnsupportedHost {
                architecture: architecture.to_string(),
                operating_system: operating_system.to_string(),
                family: family.to_string(),
                environment: environment.to_string(),
            });
        }
    };
    RuntimeTargetTriple::new(triple).map_err(|_| ProviderExecutableError::UnsupportedHost {
        architecture: std::env::consts::ARCH.to_string(),
        operating_system: std::env::consts::OS.to_string(),
        family: std::env::consts::FAMILY.to_string(),
        environment: compiled_target_environment().to_string(),
    })
}

const fn compiled_target_environment() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn stage_executable(
    path: &Path,
    pin: &ProviderPin,
) -> Result<StagedProviderExecutable, ProviderExecutableError> {
    let (mut source, _) = validate_executable(path, pin)?;
    source
        .seek(SeekFrom::Start(0))
        .map_err(|source| ProviderExecutableError::Io {
            operation: "rewind",
            path: path.to_path_buf(),
            source,
        })?;
    let directory = tempfile::Builder::new()
        .prefix("ripht-provider-")
        .tempdir()
        .map_err(|source| ProviderExecutableError::Io {
            operation: "create private staging directory",
            path: std::env::temp_dir(),
            source,
        })?;
    let staged = directory.path().join(STATIC_PHP_CLI_PROVIDER);
    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|source| ProviderExecutableError::Io {
            operation: "create private staged executable",
            path: staged.clone(),
            source,
        })?;
    io::copy(&mut source, &mut destination).map_err(|source| ProviderExecutableError::Io {
        operation: "copy reviewed provider",
        path: staged.clone(),
        source,
    })?;
    destination
        .sync_all()
        .map_err(|source| ProviderExecutableError::Io {
            operation: "sync private staged executable",
            path: staged.clone(),
            source,
        })?;
    set_staged_permissions(&staged, directory.path())?;
    File::open(directory.path())
        .and_then(|directory| directory.sync_all())
        .map_err(|source| ProviderExecutableError::Io {
            operation: "sync private staging directory",
            path: directory.path().to_path_buf(),
            source,
        })?;
    let (file, _) = validate_executable(&staged, pin)?;
    Ok(StagedProviderExecutable {
        directory: Some(directory),
        path: staged,
        file,
    })
}

#[cfg(unix)]
fn open_file_sha256(file: &File, path: &Path) -> Result<String, ProviderExecutableError> {
    use std::os::unix::fs::FileExt;

    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut offset = 0_u64;
    loop {
        let read =
            file.read_at(&mut buffer, offset)
                .map_err(|source| ProviderExecutableError::Io {
                    operation: "hash open descriptor",
                    path: path.to_path_buf(),
                    source,
                })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        offset = offset
            .checked_add(read as u64)
            .ok_or_else(|| ProviderExecutableError::Io {
                operation: "hash open descriptor",
                path: path.to_path_buf(),
                source: io::Error::other("provider file length overflow"),
            })?;
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(not(unix))]
fn open_file_sha256(file: &File, path: &Path) -> Result<String, ProviderExecutableError> {
    let mut file = file
        .try_clone()
        .map_err(|source| ProviderExecutableError::Io {
            operation: "clone open descriptor",
            path: path.to_path_buf(),
            source,
        })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| ProviderExecutableError::Io {
            operation: "rewind open descriptor",
            path: path.to_path_buf(),
            source,
        })?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|source| ProviderExecutableError::Io {
        operation: "hash open descriptor",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(unix)]
fn set_staged_permissions(path: &Path, directory: &Path) -> Result<(), ProviderExecutableError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o500)).map_err(|source| {
        ProviderExecutableError::Io {
            operation: "make staged executable immutable",
            path: path.to_path_buf(),
            source,
        }
    })?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o500)).map_err(|source| {
        ProviderExecutableError::Io {
            operation: "make staging directory immutable",
            path: directory.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_staged_permissions(_path: &Path, _directory: &Path) -> Result<(), ProviderExecutableError> {
    Ok(())
}

fn validate_executable(
    path: &Path,
    pin: &ProviderPin,
) -> Result<(File, PathBuf), ProviderExecutableError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| ProviderExecutableError::Io {
        operation: "inspect",
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ProviderExecutableError::SymbolicLink {
            path: path.to_path_buf(),
        });
    }
    if !metadata.is_file() {
        return Err(ProviderExecutableError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    if !is_executable(&metadata) {
        return Err(ProviderExecutableError::NotExecutable {
            path: path.to_path_buf(),
        });
    }

    let canonical = fs::canonicalize(path).map_err(|source| ProviderExecutableError::Io {
        operation: "resolve",
        path: path.to_path_buf(),
        source,
    })?;
    let mut file = File::open(&canonical).map_err(|source| ProviderExecutableError::Io {
        operation: "open",
        path: canonical.clone(),
        source,
    })?;
    let opened = file
        .metadata()
        .map_err(|source| ProviderExecutableError::Io {
            operation: "inspect opened",
            path: canonical.clone(),
            source,
        })?;
    let requested = fs::symlink_metadata(path).map_err(|source| ProviderExecutableError::Io {
        operation: "reinspect requested",
        path: path.to_path_buf(),
        source,
    })?;
    let current =
        fs::symlink_metadata(&canonical).map_err(|source| ProviderExecutableError::Io {
            operation: "reinspect",
            path: canonical.clone(),
            source,
        })?;
    if requested.file_type().is_symlink()
        || !requested.is_file()
        || !is_executable(&requested)
        || !same_file(&opened, &requested)
        || current.file_type().is_symlink()
        || !current.is_file()
        || !is_executable(&current)
        || !same_file(&opened, &current)
    {
        return Err(ProviderExecutableError::ChangedDuringValidation { path: canonical });
    }

    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|source| ProviderExecutableError::Io {
        operation: "hash",
        path: canonical.clone(),
        source,
    })?;
    let found = format!("{:x}", digest.finalize());
    if found != pin.executable_sha256() {
        return Err(ProviderExecutableError::DigestMismatch {
            path: canonical,
            expected: pin.executable_sha256().to_string(),
            found,
        });
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|source| ProviderExecutableError::Io {
            operation: "rewind",
            path: canonical.clone(),
            source,
        })?;
    Ok((file, canonical))
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.len() == right.len() && left.modified().ok() == right.modified().ok()
}

fn render_craft(recipe: &RuntimeRecipe, source_locations: &BTreeMap<String, String>) -> String {
    let mut lines = vec![
        format!("php-version: {}", yaml_string(recipe.php_version())),
        "clean-build: true".to_string(),
        yaml_sequence(
            "extensions",
            recipe
                .extensions()
                .iter()
                .map(|extension| extension.name().as_str()),
        ),
        yaml_sequence("packages", recipe.packages().iter().map(String::as_str)),
        yaml_sequence(
            "sapi",
            recipe.sapis().iter().map(|sapi| match sapi {
                BuildSapi::Cli => "cli",
                BuildSapi::Embed => "embed",
            }),
        ),
    ];

    let configuration = recipe.php_configuration();
    if configuration.file_path().is_none() && configuration.scan_directory().is_none() {
        lines.push("build-options: {}".to_string());
    } else {
        lines.push("build-options:".to_string());
        if let Some(path) = configuration.file_path() {
            lines.push(format!("  with-config-file-path: {}", yaml_string(path)));
        }
        if let Some(path) = configuration.scan_directory() {
            lines.push(format!(
                "  with-config-file-scan-dir: {}",
                yaml_string(path)
            ));
        }
    }

    lines.extend([
        "download-options:".to_string(),
        format!(
            "  prefer-binary: {}",
            matches!(
                recipe.package_source_policy(),
                PackageSourcePolicy::PreferBinary
            )
        ),
    ]);
    if !source_locations.is_empty() {
        lines.push("  custom-url:".to_string());
        lines.extend(source_locations.iter().map(|(name, location)| {
            format!("    - {}", yaml_string(&format!("{name}:{location}")))
        }));
    }
    lines.extend([
        "craft-options:".to_string(),
        "  doctor: true".to_string(),
        "  download: true".to_string(),
    ]);
    lines.join("\n") + "\n"
}

fn yaml_sequence<'a>(name: &str, values: impl Iterator<Item = &'a str>) -> String {
    let values = values.collect::<Vec<_>>();
    if values.is_empty() {
        return format!("{name}: []");
    }

    let mut lines = Vec::with_capacity(values.len() + 1);
    lines.push(format!("{name}:"));
    lines.extend(
        values
            .into_iter()
            .map(|value| format!("  - {}", yaml_string(value))),
    );
    lines.join("\n")
}

fn yaml_string(value: &str) -> String {
    match serde_json::to_string(value) {
        Ok(value) => value,
        Err(error) => unreachable!("serializing a UTF-8 string failed: {error}"),
    }
}

/// Failure while validating a pinned provider executable.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderExecutableError {
    /// This build of `ripht-build` cannot derive a supported native target.
    #[error(
        "unsupported provider host: architecture={architecture:?}, operating_system={operating_system:?}, family={family:?}, environment={environment:?}"
    )]
    UnsupportedHost {
        /// Compiled target architecture.
        architecture: String,
        /// Compiled target operating system.
        operating_system: String,
        /// Compiled target family.
        family: String,
        /// Compiled target environment.
        environment: String,
    },
    /// The provider pin names another implementation.
    #[error("unexpected runtime provider {found:?}; expected {expected:?}")]
    UnexpectedProvider {
        /// Required provider identifier.
        expected: &'static str,
        /// Provider identifier in the pin.
        found: String,
    },
    /// The provider executable was built for another host target.
    #[error("provider host target mismatch: expected {expected:?}, found {found:?}")]
    HostTargetMismatch {
        /// Target declared by the provider pin.
        expected: String,
        /// Actual compiled host target.
        found: String,
    },
    /// A filesystem operation failed.
    #[error("failed to {operation} provider executable {path}: {source}")]
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Provider path being inspected.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// The provider path is a symbolic link.
    #[error("provider executable must not be a symbolic link: {path}")]
    SymbolicLink {
        /// Rejected path.
        path: PathBuf,
    },
    /// The provider path is not a regular file.
    #[error("provider executable must be a regular file: {path}")]
    NotRegularFile {
        /// Rejected path.
        path: PathBuf,
    },
    /// The provider file lacks an executable permission bit.
    #[error("provider file is not executable: {path}")]
    NotExecutable {
        /// Rejected path.
        path: PathBuf,
    },
    /// The provider path changed while it was being validated.
    #[error("provider executable changed during validation: {path}")]
    ChangedDuringValidation {
        /// Changed path.
        path: PathBuf,
    },
    /// Provider bytes do not match the reviewed digest.
    #[error("provider executable digest mismatch for {path}: expected {expected}, found {found}")]
    DigestMismatch {
        /// Rejected path.
        path: PathBuf,
        /// Reviewed digest.
        expected: String,
        /// Digest read from the file.
        found: String,
    },
}

/// Failure while executing one descriptor-bound provider command.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderCommandExecutionError {
    /// The execution policy has no useful deadline or output bound.
    #[error(
        "invalid provider execution policy: timeout {timeout:?}, shutdown grace {shutdown_grace:?}, output {output_limit_bytes} bytes"
    )]
    InvalidPolicy {
        /// Command deadline.
        timeout: Duration,
        /// TERM-to-KILL grace period.
        shutdown_grace: Duration,
        /// Retained output limit.
        output_limit_bytes: usize,
    },
    /// The open provider descriptor no longer matches its reviewed identity.
    #[error(transparent)]
    Executable(#[from] ProviderExecutableError),
    /// This platform has no reviewed descriptor execution path.
    #[error("descriptor-bound provider execution is unsupported on {operating_system}")]
    DescriptorExecutionUnsupported {
        /// Compiled operating system.
        operating_system: &'static str,
    },
    /// The platform descriptor filesystem is unavailable.
    #[error("provider descriptor execution path is unavailable at {}: {source}", path.display())]
    DescriptorExecutionUnavailable {
        /// Expected descriptor path.
        path: PathBuf,
        /// Filesystem failure.
        #[source]
        source: io::Error,
    },
    /// The descriptor path does not refer to the validated open file.
    #[error("provider descriptor path changed identity: {}", path.display())]
    DescriptorIdentityMismatch {
        /// Rejected descriptor path.
        path: PathBuf,
    },
    /// The private macOS pathname no longer names the retained open file.
    #[error("provider execution path changed identity: {}", path.display())]
    PathIdentityMismatch {
        /// Changed private staged path.
        path: PathBuf,
    },
    /// The command's working-directory path no longer names the bound directory.
    #[error("provider working directory changed identity at {}: {source}", path.display())]
    WorkingDirectoryChanged {
        /// Changed working-directory path.
        path: PathBuf,
        /// Filesystem or identity failure.
        #[source]
        source: io::Error,
    },
    /// The staged `craft.yml` path or bytes changed.
    #[error("staged craft manifest changed at {}: {source}", path.display())]
    CraftManifestChanged {
        /// Changed craft-manifest path.
        path: PathBuf,
        /// Filesystem or identity failure.
        #[source]
        source: io::Error,
    },
    /// A private staged source path or its retained bytes changed.
    #[error("staged source archive changed at {}: {source}", path.display())]
    SourceArchiveChanged {
        /// Changed staged-source path.
        path: PathBuf,
        /// Filesystem or identity failure.
        #[source]
        source: io::Error,
    },
    /// Processkit could not start, supervise, or collect the command.
    #[error("provider command execution failed: {0}")]
    Execution(#[source] processkit::Error),
}

/// Failure while deriving a Static PHP CLI build plan.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderPlanError {
    /// The pinned executable no longer matches its validated identity.
    #[error(transparent)]
    Executable(#[from] ProviderExecutableError),
    /// The provider working directory could not be resolved once for planning.
    #[error("failed to resolve provider working directory {path}: {source}")]
    WorkingDirectory {
        /// Directory supplied by the caller.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// Staging the exact generated craft bytes failed.
    #[error("failed to {operation} at {path}: {source}")]
    CraftManifestIo {
        /// Operation that failed.
        operation: &'static str,
        /// Path being accessed.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// Static PHP CLI is being asked to produce a runtime for another target.
    #[error("recipe target mismatch: expected {expected:?}, found {found:?}")]
    RecipeTargetMismatch {
        /// Native host target required by this provider.
        expected: String,
        /// Target requested by the recipe.
        found: String,
    },
    /// A validated recipe target has no Static PHP CLI target spelling.
    #[error("Static PHP CLI does not support runtime target {found:?}")]
    UnsupportedBuildTarget {
        /// Target requested by the recipe.
        found: String,
    },
    /// A provider package or artifact identifier is unsafe.
    #[error("invalid provider package or artifact name {value:?}")]
    InvalidProviderName {
        /// Rejected name.
        value: String,
    },
    /// A build lock belongs to another provider executable.
    #[error("runtime build lock belongs to another provider")]
    BuildLockProviderMismatch,
    /// A replay lock does not belong to the supplied recipe.
    #[error("runtime replay lock does not match its recipe: {0}")]
    ReplayRecipe(#[source] crate::RuntimeBuildLockRecipeError),
    /// One artifact named by the replay lock was not supplied.
    #[error("runtime replay artifact {name:?} was not supplied")]
    MissingReplayArtifact {
        /// Missing artifact name.
        name: String,
    },
    /// A replay artifact was supplied without a matching lock entry.
    #[error("runtime replay artifact {name:?} is absent from the build lock")]
    UnexpectedReplayArtifact {
        /// Unexpected artifact name.
        name: String,
    },
    /// A replay artifact path could not be read without following filesystem links.
    #[error("could not read a replay artifact: {0}")]
    ReplayArtifactRead(#[source] crate::StaticPhpCliOutputReadError),
    /// A replay file differs from the digest in the lock.
    #[error("replay artifact {name:?} digest mismatch: expected {expected}, found {found}")]
    ReplayArtifactDigestMismatch {
        /// Artifact name.
        name: String,
        /// Digest stored in the lock.
        expected: String,
        /// Digest observed from the supplied file.
        found: String,
    },
    /// A replay directory or its deterministic archive differs from the lock.
    #[error(
        "replay directory {name:?} identity mismatch: tree expected {expected_tree}, found {found_tree}; archive expected {expected_replay}, found {found_replay}"
    )]
    ReplayDirectoryDigestMismatch {
        /// Artifact name.
        name: String,
        /// Canonical tree digest stored in the lock.
        expected_tree: String,
        /// Canonical tree digest observed from the supplied directory.
        found_tree: String,
        /// Deterministic replay archive digest stored in the lock.
        expected_replay: String,
        /// Deterministic replay archive digest produced from the supplied directory.
        found_replay: String,
    },
    /// Source replacements need a separately validated provider registry staging step.
    #[error("{count} source override(s) require validated provider registry staging")]
    SourceOverridesRequireStaging {
        /// Number of unapplied source overrides.
        count: usize,
    },
    /// A required source archive was not supplied.
    #[error("source override {name:?} has no staged archive")]
    MissingSourceArchive {
        /// Missing artifact name.
        name: String,
    },
    /// An archive was supplied for an artifact the recipe does not override.
    #[error("source archive {name:?} is not declared by the recipe")]
    UnexpectedSourceArchive {
        /// Unexpected artifact name.
        name: String,
    },
    /// A source URL omits a provider-supported archive suffix.
    #[error("source override {name:?} has an unsupported archive format: {location}")]
    UnsupportedSourceArchiveFormat {
        /// Artifact name.
        name: String,
        /// Declared source location.
        location: String,
    },
    /// A source archive path is a symlink or non-file.
    #[error("source override {name:?} must be a regular non-symlink file: {path}")]
    UnsafeSourceArchive {
        /// Artifact name.
        name: String,
        /// Rejected path.
        path: PathBuf,
    },
    /// A source archive changed while it was being copied.
    #[error("source override {name:?} changed during validation: {path}")]
    SourceArchiveChanged {
        /// Artifact name.
        name: String,
        /// Changed path.
        path: PathBuf,
    },
    /// A source archive does not match its recipe digest.
    #[error("source override {name:?} digest mismatch: expected {expected}, found {found}")]
    SourceArchiveDigestMismatch {
        /// Artifact name.
        name: String,
        /// Recipe digest.
        expected: String,
        /// Observed digest.
        found: String,
    },
    /// A source archive staging operation failed.
    #[error("failed to {operation} at {path}: {source}")]
    SourceIo {
        /// Operation that failed.
        operation: &'static str,
        /// Path being accessed.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// A staged source path cannot be represented as a provider URL.
    #[error("staged source path is not UTF-8: {path}")]
    NonUtf8SourcePath {
        /// Rejected path.
        path: PathBuf,
    },
}

/// Failure while validating provider output identities.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderOutputError {
    /// The recipe cannot be built by this native provider.
    #[error(transparent)]
    Plan(#[from] ProviderPlanError),
    /// The supplied recipe identity could not be computed.
    #[error("could not compute runtime recipe identity: {0}")]
    RecipeIdentity(#[source] crate::RuntimeRecipeJsonError),
    /// Provider output was validated against another recipe.
    #[error("provider output belongs to another runtime recipe")]
    RecipeMismatch,
    /// A replay resolved bytes or identities different from its build lock.
    #[error("provider replay output differs from the runtime build lock")]
    ReplayMismatch,
    /// Provider output came from another Static PHP CLI release.
    #[error("provider version mismatch: expected {expected:?}, found {found:?}")]
    ProviderVersionMismatch {
        /// Reviewed provider version.
        expected: String,
        /// Version recorded by the provider output.
        found: String,
    },
    /// The provider resolved another PHP patch release.
    #[error("resolved PHP version mismatch: expected {expected:?}, found {found:?}")]
    PhpVersionMismatch {
        /// Recipe patch version.
        expected: String,
        /// Provider-reported patch version.
        found: String,
    },
    /// The provider emitted artifacts for another target.
    #[error("provider output target mismatch: expected {expected:?}, found {found:?}")]
    TargetMismatch {
        /// Recipe target.
        expected: String,
        /// Provider output target.
        found: String,
    },
    /// The provider output omitted the PHP source archive identity.
    #[error("provider output is missing the php-src source identity")]
    MissingPhpSource,
    /// The provider labeled PHP source bytes as a binary artifact.
    #[error("provider output must resolve php-src as a source artifact")]
    PhpSourceNotSource,
    /// Artifact identities violate the immutable build-lock contract.
    #[error(transparent)]
    BuildLock(#[from] RuntimeBuildLockCreateError),
}

/// Renders the Static PHP CLI craft manifest for `recipe` without a provider
/// executable, for a provider that runs from its source tree.
///
/// Each digest-pinned source override is copied from `archives` into
/// `staging`, an existing directory the caller keeps until the run ends,
/// verified against the recipe's digest, and named in the manifest by its
/// staged path.
pub fn render_static_php_cli_craft(
    recipe: &RuntimeRecipe,
    archives: &BTreeMap<String, PathBuf>,
    staging: &Path,
) -> Result<String, ProviderPlanError> {
    check_source_archive_names(recipe, archives)?;
    let staging = fs::canonicalize(staging).map_err(|source| ProviderPlanError::SourceIo {
        operation: "resolve source staging directory",
        path: staging.to_path_buf(),
        source,
    })?;
    let mut locations = BTreeMap::new();
    for (name, source) in recipe.source_overrides() {
        let suffix = source_archive_suffix(source.location()).ok_or_else(|| {
            ProviderPlanError::UnsupportedSourceArchiveFormat {
                name: name.clone(),
                location: source.location().to_string(),
            }
        })?;
        let staged = staging.join(format!("{name}{suffix}"));
        stage_source_archive(&archives[name], &staged, name, source.sha256())?;
        locations.insert(name.clone(), file_url(&staged)?);
    }
    Ok(render_craft(recipe, &locations))
}

/// Binds the output of one Static PHP CLI run to `provider` without invoking a
/// pinned executable, as when the provider runs from its source tree.
///
/// `provider` names the source the run used: its version must be the one the
/// run recorded, and its digest identifies that source tree. Every other check
/// [`StaticPhpCliProvider::build_lock`] applies to the output applies here.
pub fn source_build_lock(
    recipe: &RuntimeRecipe,
    output: StaticPhpCliOutput,
    provider: ProviderPin,
) -> Result<RuntimeBuildLock, ProviderOutputError> {
    let recipe_sha256 = recipe
        .sha256()
        .map_err(ProviderOutputError::RecipeIdentity)?;
    if output.recipe_sha256 != recipe_sha256 {
        return Err(ProviderOutputError::RecipeMismatch);
    }
    if output.provider_version != provider.version()
        && output.provider_version != reviewed_upstream_version(provider.version())
    {
        return Err(ProviderOutputError::ProviderVersionMismatch {
            expected: provider.version().to_string(),
            found: output.provider_version,
        });
    }
    if output.php_version != recipe.php_version() {
        return Err(ProviderOutputError::PhpVersionMismatch {
            expected: recipe.php_version().to_string(),
            found: output.php_version,
        });
    }
    if output.target != *recipe.target() {
        return Err(ProviderOutputError::TargetMismatch {
            expected: recipe.target().triple().to_string(),
            found: output.target.triple().to_string(),
        });
    }

    let php_source = output
        .artifacts
        .iter()
        .find(|artifact| artifact.name() == "php-src")
        .ok_or(ProviderOutputError::MissingPhpSource)?;
    if php_source.kind() != ResolvedArtifactKind::Source {
        return Err(ProviderOutputError::PhpSourceNotSource);
    }

    RuntimeBuildLock::new_with_resolved_extensions(
        recipe,
        provider,
        output.resolved_extensions,
        output.artifacts,
    )
    .map_err(ProviderOutputError::BuildLock)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ripht_runtime_manifest::{
        BuiltExtension, BuiltExtensions, ExtensionArtifact, ExtensionInputs, ExtensionSource,
        PhpExtensionName, ProviderPin, RuntimeTargetTriple,
    };
    use sha2::{Digest, Sha256};

    #[cfg(target_os = "macos")]
    use super::ProviderExecutableError;
    #[cfg(target_os = "linux")]
    use super::provider_process_command;
    use super::{
        ProviderCommandExecution, ProviderCommandExecutionError, ProviderCommandOutcome,
        ProviderOutputError, ProviderPlanError, StaticPhpCliOutput, StaticPhpCliProvider,
        replay_extensions_match, reviewed_upstream_version, runtime_target_for_execution,
        static_php_cli_build_target, static_php_cli_execution_target,
    };
    use crate::PackageSourcePolicy;
    use crate::spc_output::stage_directory_replay_archive;
    use crate::{
        BuildSapi, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock, RuntimeRecipe,
    };

    #[test]
    fn linux_provider_execution_targets_produce_musl_runtimes() {
        assert_eq!(
            runtime_target_for_execution("aarch64-unknown-linux-gnu"),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(
            runtime_target_for_execution("x86_64-unknown-linux-gnu"),
            Some("x86_64-unknown-linux-musl")
        );
    }

    #[test]
    fn static_php_cli_targets_bind_the_runtime_libc() {
        assert_eq!(
            static_php_cli_build_target(
                &RuntimeTargetTriple::new("aarch64-unknown-linux-musl").unwrap()
            )
            .unwrap(),
            "aarch64-linux-musl"
        );
        assert_eq!(
            static_php_cli_build_target(
                &RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap()
            )
            .unwrap(),
            "x86_64-linux-musl"
        );
        assert_eq!(
            static_php_cli_build_target(&RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap())
                .unwrap(),
            "native-macos"
        );
    }

    #[test]
    fn command_execution_rejects_invalid_shutdown_grace() {
        let unbounded = ProviderCommandExecution::new(Duration::from_secs(1), Duration::MAX, 4096);
        let zero = ProviderCommandExecution::new(Duration::from_secs(1), Duration::ZERO, 4096);

        assert!(matches!(
            unbounded.unwrap_err(),
            ProviderCommandExecutionError::InvalidPolicy {
                shutdown_grace: Duration::MAX,
                ..
            }
        ));
        assert!(matches!(
            zero.unwrap_err(),
            ProviderCommandExecutionError::InvalidPolicy {
                shutdown_grace: Duration::ZERO,
                ..
            }
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn provider_self_path_names_the_executed_image() {
        let executable = PathBuf::from("/proc/123/fd/42");
        let command = provider_process_command(executable.clone());

        assert_eq!(command.configured_arg0(), Some(executable.as_os_str()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_execution_handles_staged_path_replacement_by_platform() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let bytes = fs::read("/bin/echo").unwrap();
        #[cfg(target_os = "macos")]
        let bytes = b"#!/bin/sh\nprintf '%s\\n' \"$*\"\n".to_vec();
        let executable = root.path().join("spc");
        fs::write(&executable, &bytes).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let provider = StaticPhpCliProvider::open(
            &executable,
            ProviderPin::new(
                "static-php-cli",
                "test",
                static_php_cli_execution_target().unwrap(),
                format!("{:x}", Sha256::digest(&bytes)),
            )
            .unwrap(),
        )
        .unwrap();
        let plan = provider
            .capabilities_plan(root.path(), root.path().join("capabilities.json"))
            .unwrap();

        let staged = provider.executable().to_path_buf();
        let staging_directory = staged.parent().unwrap();
        fs::set_permissions(staging_directory, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&staged, staging_directory.join("retired")).unwrap();
        fs::write(&staged, b"#!/bin/sh\necho replacement\n").unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();

        let execution =
            ProviderCommandExecution::new(Duration::from_secs(5), Duration::from_secs(1), 4096)
                .unwrap();
        let result = plan.execute(&execution).await;

        #[cfg(target_os = "linux")]
        {
            let output = result.unwrap();
            assert_eq!(output.outcome(), ProviderCommandOutcome::Exited(0));
            assert!(output.is_success());
            assert!(!output.truncated());
            assert!(
                String::from_utf8(output.stdout().to_vec())
                    .unwrap()
                    .contains("dev:dump-capabilities")
            );
            assert_ne!(output.stdout(), b"replacement\n");
        }
        #[cfg(target_os = "macos")]
        assert!(matches!(
            result.unwrap_err(),
            ProviderCommandExecutionError::Executable(
                ProviderExecutableError::DigestMismatch { .. }
            )
        ));
    }

    #[test]
    fn processkit_outcomes_keep_their_detail() {
        for (outcome, expected) in [
            (
                processkit::Outcome::Exited(3),
                ProviderCommandOutcome::Exited(3),
            ),
            (
                processkit::Outcome::Signalled(Some(9)),
                ProviderCommandOutcome::Signaled(Some(9)),
            ),
            (
                processkit::Outcome::TimedOut,
                ProviderCommandOutcome::TimedOut,
            ),
            (
                processkit::Outcome::InactivityTimedOut,
                ProviderCommandOutcome::InactivityTimedOut,
            ),
        ] {
            assert_eq!(ProviderCommandOutcome::from_processkit(outcome), expected);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_execution_runs_one_bounded_native_process() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let bytes = fs::read("/bin/echo").unwrap();
        #[cfg(target_os = "macos")]
        let bytes = b"#!/bin/sh\nprintf '%s\\n' \"$*\"\n".to_vec();
        let executable = root.path().join("spc");
        fs::write(&executable, &bytes).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let provider = StaticPhpCliProvider::open(
            &executable,
            ProviderPin::new(
                "static-php-cli",
                "test",
                static_php_cli_execution_target().unwrap(),
                format!("{:x}", Sha256::digest(&bytes)),
            )
            .unwrap(),
        )
        .unwrap();
        let plan = provider
            .capabilities_plan(root.path(), root.path().join("capabilities.json"))
            .unwrap();
        let execution =
            ProviderCommandExecution::new(Duration::from_secs(5), Duration::from_secs(1), 4096)
                .unwrap();

        let output = plan.execute(&execution).await.unwrap();

        assert_eq!(output.outcome(), ProviderCommandOutcome::Exited(0));
        assert!(output.is_success());
        assert!(!output.truncated());
        assert!(
            String::from_utf8(output.stdout().to_vec())
                .unwrap()
                .contains("dev:dump-capabilities")
        );
    }

    #[test]
    fn provider_execution_targets_preserve_platform_and_architecture() {
        assert_eq!(
            runtime_target_for_execution("aarch64-apple-darwin"),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(
            runtime_target_for_execution("riscv64gc-unknown-linux-gnu"),
            None
        );
    }

    #[test]
    fn replay_compares_extension_identity_not_staged_artifact_details() {
        let digest = "a".repeat(64);
        let swoole = |location: &str, version: Option<&str>| {
            BuiltExtensions::new([BuiltExtension::third_party(
                PhpExtensionName::new("swoole").unwrap(),
                [ExtensionSource::Explicit],
                version.map(str::to_string),
                ExtensionArtifact::new(&digest, location).unwrap(),
            )
            .unwrap()])
            .unwrap()
        };
        let original = swoole("https://example.com/swoole.tgz", Some("6.0.2"));

        assert!(replay_extensions_match(
            &original,
            &swoole("file:///stage/swoole.tgz", None)
        ));

        let bundled = BuiltExtensions::new([BuiltExtension::builtin(
            PhpExtensionName::new("swoole").unwrap(),
            [ExtensionSource::Explicit],
            None,
        )
        .unwrap()])
        .unwrap();
        let dependency = BuiltExtensions::new([BuiltExtension::builtin(
            PhpExtensionName::new("swoole").unwrap(),
            [ExtensionSource::Dependency],
            None,
        )
        .unwrap()])
        .unwrap();
        assert!(!replay_extensions_match(&original, &bundled));
        assert!(!replay_extensions_match(&bundled, &dependency));
        assert!(!replay_extensions_match(
            &original,
            &BuiltExtensions::default()
        ));
    }

    #[test]
    fn reviewed_provider_build_metadata_is_not_required_from_upstream_output() {
        assert_eq!(
            reviewed_upstream_version("3.0.0-alpha1+ripht.1"),
            "3.0.0-alpha1"
        );
        assert_eq!(reviewed_upstream_version("3.0.0-alpha1"), "3.0.0-alpha1");
    }

    #[test]
    fn provider_output_cannot_cross_recipe_identity() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("spc");
        let bytes = b"reviewed provider";
        fs::write(&executable, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let execution_target = static_php_cli_execution_target().unwrap();
        let runtime_target = RuntimeTargetTriple::new(
            runtime_target_for_execution(execution_target.triple()).unwrap(),
        )
        .unwrap();
        let provider = StaticPhpCliProvider::open(
            executable,
            ProviderPin::new(
                "static-php-cli",
                "3.0.0-alpha1+ripht.1",
                execution_target,
                format!("{:x}", Sha256::digest(bytes)),
            )
            .unwrap(),
        )
        .unwrap();
        let recipe = RuntimeRecipe::builder(
            "8.5.12",
            runtime_target.clone(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .build()
        .unwrap();
        let artifact_bytes = b"locked php source";
        let artifact_digest = format!("{:x}", Sha256::digest(artifact_bytes));
        let artifact = ResolvedArtifact::new(
            "php-src",
            ResolvedArtifactKind::Source,
            "https://example.com/php.tar.xz",
            &artifact_digest,
        )
        .unwrap();
        let output = StaticPhpCliOutput::new_validated(
            recipe.sha256().unwrap(),
            "3.0.0-alpha1+ripht.1",
            "8.5.12",
            runtime_target.clone(),
            BuiltExtensions::default(),
            vec![artifact.clone()],
        );
        let build_lock = provider.build_lock(&recipe, output).unwrap();
        let archive = directory.path().join("php.tar.xz");
        fs::write(&archive, artifact_bytes).unwrap();
        let replay = provider
            .replay_plan(
                &recipe,
                &build_lock,
                directory.path(),
                "replay.yml",
                &BTreeMap::from([("php-src".to_string(), archive)]),
            )
            .unwrap();
        assert!(replay.craft().contains("php-src:file://"));
        let replay_output = StaticPhpCliOutput::new_validated(
            recipe.sha256().unwrap(),
            "3.0.0-alpha1+ripht.1",
            "8.5.12",
            runtime_target.clone(),
            BuiltExtensions::default(),
            vec![artifact.clone()],
        );
        provider
            .validate_replay(&recipe, &build_lock, replay_output)
            .unwrap();
        let changed_closure = BuiltExtensions::new([BuiltExtension::builtin(
            PhpExtensionName::new("implicit_dependency").unwrap(),
            [ExtensionSource::Dependency],
            None,
        )
        .unwrap()])
        .unwrap();
        let replay_output = StaticPhpCliOutput::new_validated(
            recipe.sha256().unwrap(),
            "3.0.0-alpha1+ripht.1",
            "8.5.12",
            runtime_target.clone(),
            changed_closure,
            vec![artifact.clone()],
        );
        assert!(matches!(
            provider
                .validate_replay(&recipe, &build_lock, replay_output)
                .unwrap_err(),
            ProviderOutputError::ReplayMismatch
        ));

        let another_recipe = RuntimeRecipe::builder(
            "8.5.12",
            runtime_target.clone(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Cli)
        .build()
        .unwrap();
        let output = StaticPhpCliOutput::new_validated(
            recipe.sha256().unwrap(),
            "3.0.0-alpha1+ripht.1",
            "8.5.12",
            runtime_target,
            BuiltExtensions::default(),
            vec![artifact],
        );
        assert!(matches!(
            provider.build_lock(&another_recipe, output).unwrap_err(),
            ProviderOutputError::RecipeMismatch
        ));
    }

    #[test]
    fn directory_artifacts_replay_through_deterministic_archives() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("spc");
        let provider_bytes = b"reviewed provider";
        fs::write(&executable, provider_bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let execution_target = static_php_cli_execution_target().unwrap();
        let runtime_target = RuntimeTargetTriple::new(
            runtime_target_for_execution(execution_target.triple()).unwrap(),
        )
        .unwrap();
        let provider = StaticPhpCliProvider::open(
            executable,
            ProviderPin::new(
                "static-php-cli",
                "3.0.0-alpha1+ripht.1",
                execution_target,
                format!("{:x}", Sha256::digest(provider_bytes)),
            )
            .unwrap(),
        )
        .unwrap();
        let recipe = RuntimeRecipe::builder(
            "8.5.12",
            runtime_target.clone(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();
        let php_bytes = b"locked php source";
        let php_digest = format!("{:x}", Sha256::digest(php_bytes));
        let php = ResolvedArtifact::new(
            "php-src",
            ResolvedArtifactKind::Source,
            "https://example.com/php.tar.xz",
            &php_digest,
        )
        .unwrap();
        let source_tree = directory.path().join("ext-zstd");
        fs::create_dir(&source_tree).unwrap();
        fs::write(source_tree.join("config.m4"), b"PHP_ARG_ENABLE(zstd)").unwrap();
        fs::create_dir(source_tree.join("src")).unwrap();
        fs::write(source_tree.join("src/zstd.c"), b"extension source").unwrap();
        let identity = stage_directory_replay_archive(&source_tree, io::sink()).unwrap();
        let extension = ResolvedArtifact::new_directory(
            "ext-zstd",
            ResolvedArtifactKind::Source,
            "https://github.com/kjdev/php-ext-zstd",
            &identity.tree_sha256,
            &identity.replay_sha256,
        )
        .unwrap();
        let build_lock = RuntimeBuildLock::new(
            &recipe,
            provider.pin().clone(),
            vec![php.clone(), extension],
        )
        .unwrap();
        let php_archive = directory.path().join("php.tar.xz");
        fs::write(&php_archive, php_bytes).unwrap();
        let replay_inputs = BTreeMap::from([
            ("ext-zstd".to_string(), source_tree.clone()),
            ("php-src".to_string(), php_archive),
        ]);

        let replay = provider
            .replay_plan(
                &recipe,
                &build_lock,
                directory.path(),
                "replay.yml",
                &replay_inputs,
            )
            .unwrap();
        let tar_url = replay.source_locations().get("ext-zstd").unwrap();
        assert!(tar_url.ends_with("ext-zstd.tar"));
        let tar_path = Path::new(tar_url.strip_prefix("file://").unwrap());
        let entries = tar::Archive::new(File::open(tar_path).unwrap())
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            vec![PathBuf::from("config.m4"), PathBuf::from("src/zstd.c")]
        );

        let replay_output = StaticPhpCliOutput::new_validated(
            recipe.sha256().unwrap(),
            "3.0.0-alpha1",
            "8.5.12",
            runtime_target,
            BuiltExtensions::default(),
            vec![
                php,
                ResolvedArtifact::new(
                    "ext-zstd",
                    ResolvedArtifactKind::Source,
                    tar_url,
                    identity.replay_sha256,
                )
                .unwrap(),
            ],
        );
        assert_eq!(
            provider
                .validate_replay(&recipe, &build_lock, replay_output)
                .unwrap(),
            build_lock
        );

        fs::write(source_tree.join("src/zstd.c"), b"changed extension source").unwrap();
        assert!(matches!(
            provider
                .replay_plan(
                    &recipe,
                    &build_lock,
                    directory.path(),
                    "changed-replay.yml",
                    &replay_inputs,
                )
                .unwrap_err(),
            ProviderPlanError::ReplayDirectoryDigestMismatch { .. }
        ));
    }
}
