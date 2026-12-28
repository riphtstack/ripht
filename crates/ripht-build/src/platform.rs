//! Hashing the host C compiler, macOS SDK, and compiler runtime used when
//! building a static PHP prefix.
//!
//! [`StaticPhpCliPlatformTools`] captures a private copy of the C compiler (and
//! binds the macOS SDK directory on macOS). [`collect_static_php_cli_platform_inputs`]
//! hashes those tools and locates `libclang_rt.osx.a` so the resulting
//! [`StaticPhpCliPlatformInputs`] can be recorded in `lib/ripht-link-plan.json`.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{
    Dir, Metadata as CapMetadata, MetadataExt as CapMetadataExt, OpenOptions as CapOpenOptions,
    OpenOptionsExt as CapOpenOptionsExt,
};
use processkit::{Command, JobRunner, OutputBufferPolicy, ProcessRunner};
use ripht_runtime_manifest::RuntimeTargetTriple;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::spc_prefix::StaticPhpCliPlatformInputs;

const SDK_IDENTITY_FILES: [&str; 3] = [
    "SDKSettings.json",
    "SDKSettings.plist",
    "System/Library/CoreServices/SystemVersion.plist",
];
const MAX_SDK_IDENTITY_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_SDK_IDENTITY_ENTRIES: usize = 250_000;
const MAX_COMPILER_RESOURCE_ENTRIES: usize = 4_096;

/// Host C compiler (and macOS SDK on macOS) captured for staging a static PHP prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliPlatformTools {
    kind: PlatformToolKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PlatformToolKind {
    MacOs {
        compiler: CapturedBuildTool,
        sdk: PathBuf,
    },
    Linux {
        compiler: CapturedBuildTool,
    },
}

impl StaticPhpCliPlatformTools {
    /// Captures the C compiler and binds the macOS SDK directory for staging a
    /// macOS static PHP prefix.
    ///
    /// Returns an error if `compiler` cannot be copied into private storage or
    /// `sdk` is not a real directory.
    pub fn macos(
        compiler: impl AsRef<Path>,
        sdk: impl AsRef<Path>,
    ) -> Result<Self, StaticPhpCliPlatformError> {
        let sdk =
            fs::canonicalize(sdk.as_ref()).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "resolve macOS SDK",
                path: sdk.as_ref().to_path_buf(),
                source,
            })?;
        BoundDirectory::open("macOS SDK", &sdk)?;

        Ok(Self {
            kind: PlatformToolKind::MacOs {
                compiler: CapturedBuildTool::capture("compiler", compiler.as_ref())?,
                sdk,
            },
        })
    }

    /// Captures the C compiler for staging a Linux static PHP prefix.
    ///
    /// Returns an error if `compiler` cannot be copied into private storage.
    pub fn linux(compiler: impl AsRef<Path>) -> Result<Self, StaticPhpCliPlatformError> {
        Ok(Self {
            kind: PlatformToolKind::Linux {
                compiler: CapturedBuildTool::capture("compiler", compiler.as_ref())?,
            },
        })
    }
}

/// Timeout, shutdown grace, and captured-output byte limit for running host
/// build tools (`clang`, `xcrun`) while collecting platform digests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliPlatformExecution {
    timeout: Duration,
    shutdown_grace: Duration,
    output_limit_bytes: usize,
}

impl StaticPhpCliPlatformExecution {
    /// Creates a bounded execution policy for running platform inspection commands.
    pub fn new(
        timeout: Duration,
        shutdown_grace: Duration,
        output_limit_bytes: usize,
    ) -> Result<Self, StaticPhpCliPlatformError> {
        if timeout.is_zero()
            || timeout > Duration::from_secs(i64::MAX as u64)
            || shutdown_grace.is_zero()
            || shutdown_grace > Duration::from_secs(i64::MAX as u64)
            || output_limit_bytes == 0
        {
            return Err(StaticPhpCliPlatformError::InvalidExecutionPolicy {
                timeout,
                shutdown_grace,
                output_limit_bytes,
            });
        }

        Ok(Self {
            timeout,
            shutdown_grace,
            output_limit_bytes,
        })
    }

    /// Returns the maximum wall-clock duration allowed per tool command.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns how long to wait after `SIGTERM` before sending `SIGKILL`.
    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace
    }

    /// Returns the maximum stdout and stderr bytes retained per tool command.
    pub fn output_limit_bytes(&self) -> usize {
        self.output_limit_bytes
    }
}

/// How a host build-tool command (`clang` or `xcrun`) failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum StaticPhpCliPlatformCommandFailure {
    /// The command exceeded its timeout.
    TimedOut,
    /// The command exited with a nonzero status code.
    Exited(i32),
    /// The command was terminated by a signal.
    Signaled(Option<i32>),
    /// The tool binary was missing at launch time.
    NotFound,
    /// The command failed for another process-runner reason.
    Failed,
}

/// Errors returned while hashing the host compiler, macOS SDK, or `compiler-rt`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StaticPhpCliPlatformError {
    /// The target has no static PHP construction contract.
    #[error("static PHP platform collection does not support target {target:?}")]
    UnsupportedTarget {
        /// Rejected target triple.
        target: String,
    },
    /// The supplied tool set does not match the target.
    #[error("platform tools do not match target {target:?}")]
    ToolTargetMismatch {
        /// Target triple requested by the caller.
        target: String,
    },
    /// The command policy is unbounded or invalid.
    #[error(
        "invalid platform execution policy: timeout={timeout:?}, shutdown_grace={shutdown_grace:?}, output_limit_bytes={output_limit_bytes}"
    )]
    InvalidExecutionPolicy {
        /// Rejected command deadline.
        timeout: Duration,
        /// Rejected TERM-to-KILL grace period.
        shutdown_grace: Duration,
        /// Rejected retained-output limit.
        output_limit_bytes: usize,
    },
    /// A caller-supplied tool path was relative.
    #[error("{tool} path must be absolute: {path}", path = path.display())]
    ToolPathNotAbsolute {
        /// Tool role.
        tool: &'static str,
        /// Rejected path.
        path: PathBuf,
    },
    /// A tool or content input could not be inspected.
    #[error("cannot {operation} {path}: {source}", path = path.display())]
    Io {
        /// Failed operation.
        operation: &'static str,
        /// Path involved in the operation.
        path: PathBuf,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
    /// A tool or identity file was not a private regular file.
    #[error("unsafe {input} input at {path}", path = path.display())]
    UnsafeInput {
        /// Input role.
        input: &'static str,
        /// Rejected path.
        path: PathBuf,
    },
    /// A tool did not have an executable mode bit.
    #[error("{tool} is not executable: {path}", path = path.display())]
    ToolNotExecutable {
        /// Tool role.
        tool: &'static str,
        /// Rejected path.
        path: PathBuf,
    },
    /// A validated file or path changed during collection.
    #[error("{input} changed during platform collection: {path}", path = path.display())]
    InputChanged {
        /// Input role.
        input: &'static str,
        /// Changed path.
        path: PathBuf,
    },
    /// A bounded platform command failed.
    #[error("{tool} command failed ({failure:?}): {diagnostic}")]
    Command {
        /// Tool role.
        tool: &'static str,
        /// Stable failure category.
        failure: StaticPhpCliPlatformCommandFailure,
        /// Bounded process diagnostic.
        diagnostic: String,
    },
    /// Platform-tool output exceeded the configured capture limit.
    #[error("{tool} output exceeded {limit} bytes")]
    OutputTooLarge {
        /// Tool role.
        tool: &'static str,
        /// Configured output ceiling.
        limit: usize,
    },
    /// Platform-tool output was not one absolute path.
    #[error("{tool} returned an invalid absolute path")]
    InvalidPathOutput {
        /// Tool role.
        tool: &'static str,
    },
    /// The resolved SDK path was not a directory.
    #[error("resolved macOS SDK is not a directory: {path}", path = path.display())]
    InvalidSdkDirectory {
        /// Rejected SDK path.
        path: PathBuf,
    },
    /// The SDK tree exceeded the deterministic identity traversal budget.
    #[error("macOS SDK identity exceeds its {entries}-entry or {bytes}-byte limit")]
    SdkIdentityLimit {
        /// Maximum number of entries.
        entries: usize,
        /// Maximum number of regular-file and symbolic-link bytes.
        bytes: u64,
    },
}

/// Collects the SHA-256 digests of the host C compiler (and, on macOS, the
/// SDK directory and `libclang_rt.osx.a`) for `target`.
pub async fn collect_static_php_cli_platform_inputs(
    target: &RuntimeTargetTriple,
    tools: &StaticPhpCliPlatformTools,
    execution: &StaticPhpCliPlatformExecution,
) -> Result<StaticPhpCliPlatformInputs, StaticPhpCliPlatformError> {
    match (target.os(), target.environment(), &tools.kind) {
        (Some("linux"), Some("gnu" | "musl"), PlatformToolKind::Linux { compiler }) => {
            collect_linux_inputs(compiler)
        }
        (Some("macos"), None, PlatformToolKind::MacOs { compiler, sdk }) => {
            collect_macos_inputs(compiler, sdk, execution).await
        }
        (Some("linux"), Some("gnu" | "musl"), PlatformToolKind::MacOs { .. })
        | (Some("macos"), None, PlatformToolKind::Linux { .. }) => {
            Err(StaticPhpCliPlatformError::ToolTargetMismatch {
                target: target.as_str().to_string(),
            })
        }
        _ => Err(StaticPhpCliPlatformError::UnsupportedTarget {
            target: target.as_str().to_string(),
        }),
    }
}

fn collect_linux_inputs(
    compiler: &CapturedBuildTool,
) -> Result<StaticPhpCliPlatformInputs, StaticPhpCliPlatformError> {
    compiler.ensure_unchanged()?;
    let compiler_sha256 = compiler.sha256().to_string();

    Ok(StaticPhpCliPlatformInputs::Linux { compiler_sha256 })
}

async fn collect_macos_inputs(
    compiler: &CapturedBuildTool,
    sdk: &Path,
    execution: &StaticPhpCliPlatformExecution,
) -> Result<StaticPhpCliPlatformInputs, StaticPhpCliPlatformError> {
    let compiler_sha256 = compiler.sha256().to_string();

    let resource_directory = compiler_resource_directory(compiler.source())?;
    let compiler_arguments = [
        OsString::from("-resource-dir"),
        resource_directory.as_os_str().to_owned(),
        OsString::from("-print-file-name=libclang_rt.osx.a"),
    ];
    let compiler_rt = run_path_command(compiler, &compiler_arguments, execution).await?;
    let mut compiler_rt_file = BoundRegularFile::open_input("compiler-rt", &compiler_rt)?;
    let compiler_rt_sha256 = compiler_rt_file.digest()?;
    compiler_rt_file.validate_unchanged()?;

    let sdk_sha256 = sdk_identity(sdk)?;

    compiler.ensure_unchanged()?;

    Ok(StaticPhpCliPlatformInputs::MacOs {
        compiler_sha256,
        sdk_sha256,
        compiler_rt,
        compiler_rt_sha256,
    })
}

async fn run_path_command(
    tool: &CapturedBuildTool,
    arguments: &[OsString],
    execution: &StaticPhpCliPlatformExecution,
) -> Result<PathBuf, StaticPhpCliPlatformError> {
    tool.ensure_unchanged()?;
    let command = Command::new(tool.path())
        .arg0(tool.source())
        .args(arguments)
        .timeout(execution.timeout)
        .timeout_grace(execution.shutdown_grace)
        .output_buffer(
            OutputBufferPolicy::unbounded().with_max_bytes(execution.output_limit_bytes),
        );
    let result = JobRunner::new().output_bytes(&command).await;
    tool.ensure_unchanged()?;
    let result = result.map_err(|error| command_error(tool.role(), error))?;
    if result.truncated() {
        return Err(StaticPhpCliPlatformError::OutputTooLarge {
            tool: tool.role(),
            limit: execution.output_limit_bytes,
        });
    }
    if !result.is_success() {
        return Err(command_error(
            tool.role(),
            result
                .ensure_success()
                .expect_err("unsuccessful process result"),
        ));
    }

    parse_absolute_path(tool.role(), result.stdout())
}

fn compiler_resource_directory(compiler: &Path) -> Result<PathBuf, StaticPhpCliPlatformError> {
    compiler_resource_directory_with_limit(compiler, MAX_COMPILER_RESOURCE_ENTRIES)
}

fn compiler_resource_directory_with_limit(
    compiler: &Path,
    entry_limit: usize,
) -> Result<PathBuf, StaticPhpCliPlatformError> {
    let root = compiler
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("lib/clang"))
        .ok_or_else(|| StaticPhpCliPlatformError::UnsafeInput {
            input: "compiler resource directory",
            path: compiler.to_path_buf(),
        })?;
    let entries = fs::read_dir(&root).map_err(|source| StaticPhpCliPlatformError::Io {
        operation: "read compiler resource directory",
        path: root.clone(),
        source,
    })?;
    let mut candidates = Vec::new();
    for entry in entries {
        if candidates.len() == entry_limit {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input: "compiler resource directory entry limit",
                path: root,
            });
        }
        candidates.push(entry.map(|entry| entry.path()).map_err(|source| {
            StaticPhpCliPlatformError::Io {
                operation: "read compiler resource entry",
                path: root.clone(),
                source,
            }
        })?);
    }
    candidates.sort();
    candidates.retain(|candidate| {
        let Ok(metadata) = fs::symlink_metadata(candidate) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return false;
        }
        let archive = candidate.join("lib/darwin/libclang_rt.osx.a");
        let Ok(metadata) = fs::symlink_metadata(archive) else {
            return false;
        };
        metadata.is_file() && !metadata.file_type().is_symlink()
    });
    if candidates.len() != 1 {
        return Err(StaticPhpCliPlatformError::UnsafeInput {
            input: "compiler resource directory",
            path: root,
        });
    }

    Ok(candidates.remove(0))
}

fn parse_absolute_path(
    tool: &'static str,
    output: &[u8],
) -> Result<PathBuf, StaticPhpCliPlatformError> {
    let output = std::str::from_utf8(output)
        .map_err(|_| StaticPhpCliPlatformError::InvalidPathOutput { tool })?;
    let output = output.strip_suffix('\n').unwrap_or(output);
    let output = output.strip_suffix('\r').unwrap_or(output);
    let path = Path::new(output);
    if output.is_empty()
        || output.contains('\n')
        || output.contains('\r')
        || output.contains('\0')
        || output.trim() != output
        || !path.is_absolute()
    {
        return Err(StaticPhpCliPlatformError::InvalidPathOutput { tool });
    }

    Ok(path.to_path_buf())
}

fn sdk_identity(path: &Path) -> Result<String, StaticPhpCliPlatformError> {
    sdk_identity_with_hook(path, || {})
}

fn sdk_identity_with_hook(
    path: &Path,
    after_hash: impl FnOnce(),
) -> Result<String, StaticPhpCliPlatformError> {
    let directory = BoundDirectory::open("macOS SDK", path)?;
    let mut hasher = Sha256::new();
    hasher.update(b"ripht-static-php-sdk-identity-v3");
    let mut budget = SdkIdentityBudget::production();
    let mut proofs = Vec::new();

    for relative in SDK_IDENTITY_FILES {
        directory.open_regular_file("macOS SDK identity", Path::new(relative))?;
    }
    hash_sdk_directory(
        &directory.directory,
        Path::new(""),
        &mut hasher,
        &mut budget,
        &mut proofs,
    )?;

    after_hash();
    for proof in &proofs {
        proof.validate(&directory.directory)?;
    }
    directory.validate_unchanged()?;
    Ok(format!("{:x}", hasher.finalize()))
}

struct SdkIdentityBudget {
    bytes: u64,
    entries: usize,
    max_bytes: u64,
    max_entries: usize,
}

impl SdkIdentityBudget {
    fn production() -> Self {
        Self::new(MAX_SDK_IDENTITY_BYTES, MAX_SDK_IDENTITY_ENTRIES)
    }

    fn new(max_bytes: u64, max_entries: usize) -> Self {
        Self {
            bytes: 0,
            entries: 0,
            max_bytes,
            max_entries,
        }
    }

    fn consume_entry(&mut self) -> Result<(), StaticPhpCliPlatformError> {
        self.entries = self.entries.saturating_add(1);
        self.ensure_within_limits()
    }

    fn consume_bytes(&mut self, bytes: usize) -> Result<(), StaticPhpCliPlatformError> {
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.ensure_within_limits()
    }

    fn ensure_within_limits(&self) -> Result<(), StaticPhpCliPlatformError> {
        if self.entries > self.max_entries || self.bytes > self.max_bytes {
            return Err(StaticPhpCliPlatformError::SdkIdentityLimit {
                entries: self.max_entries,
                bytes: self.max_bytes,
            });
        }

        Ok(())
    }
}

fn hash_sdk_directory(
    directory: &Dir,
    relative: &Path,
    hasher: &mut Sha256,
    budget: &mut SdkIdentityBudget,
    proofs: &mut Vec<SdkEntryProof>,
) -> Result<(), StaticPhpCliPlatformError> {
    let entries = directory
        .entries()
        .map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "read macOS SDK directory",
            path: relative.to_path_buf(),
            source,
        })?;
    let mut names = Vec::new();
    for entry in entries {
        budget.consume_entry()?;
        names.push(entry.map(|entry| entry.file_name()).map_err(|source| {
            StaticPhpCliPlatformError::Io {
                operation: "read macOS SDK entry",
                path: relative.to_path_buf(),
                source,
            }
        })?);
    }
    names.sort();

    for name in names {
        let child = relative.join(&name);
        let before =
            directory
                .symlink_metadata(&name)
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "inspect macOS SDK entry",
                    path: child.clone(),
                    source,
                })?;
        hash_path(hasher, &child);

        if before.is_dir() && !before.is_symlink() {
            hasher.update(b"directory");
            let expected = DirectorySnapshot::from_cap_metadata(&before);
            let opened = directory.open_dir_nofollow(&name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "open macOS SDK directory",
                    path: child.clone(),
                    source,
                }
            })?;
            let opened_identity =
                opened
                    .dir_metadata()
                    .map_err(|source| StaticPhpCliPlatformError::Io {
                        operation: "inspect open macOS SDK directory",
                        path: child.clone(),
                        source,
                    })?;
            if DirectorySnapshot::from_cap_metadata(&opened_identity) != expected {
                return Err(StaticPhpCliPlatformError::InputChanged {
                    input: "macOS SDK",
                    path: child,
                });
            }

            hash_sdk_directory(&opened, &child, hasher, budget, proofs)?;

            let after = directory.symlink_metadata(&name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "reinspect macOS SDK directory",
                    path: child.clone(),
                    source,
                }
            })?;
            if after.is_symlink()
                || DirectorySnapshot::from_cap_metadata(&after) != expected
                || DirectorySnapshot::from_cap_metadata(&opened.dir_metadata().map_err(
                    |source| StaticPhpCliPlatformError::Io {
                        operation: "reinspect open macOS SDK directory",
                        path: child.clone(),
                        source,
                    },
                )?) != expected
            {
                return Err(StaticPhpCliPlatformError::InputChanged {
                    input: "macOS SDK",
                    path: child,
                });
            }
            proofs.push(SdkEntryProof::Directory {
                path: child,
                snapshot: expected,
            });
        } else if before.is_file() && !before.is_symlink() {
            hasher.update(b"file");
            let mut options = CapOpenOptions::new();
            options
                .read(true)
                .follow(FollowSymlinks::No)
                .custom_flags(libc::O_NONBLOCK);
            let mut file = directory
                .open_with(&name, &options)
                .map(cap_std::fs::File::into_std)
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "open macOS SDK file",
                    path: child.clone(),
                    source,
                })?;
            let expected = FileSnapshot::from_cap_metadata(&before);
            let digest = hash_open_sdk_file(&mut file, &child, budget)?;
            hasher.update(expected.length.to_be_bytes());
            hasher.update(digest);
            let after = directory.symlink_metadata(&name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "reinspect macOS SDK file",
                    path: child.clone(),
                    source,
                }
            })?;
            let opened = file
                .metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect open macOS SDK file",
                    path: child.clone(),
                    source,
                })?;
            if after.is_symlink()
                || !after.is_file()
                || FileSnapshot::from_cap_metadata(&after) != expected
                || FileSnapshot::from_metadata(&opened) != expected
            {
                return Err(StaticPhpCliPlatformError::InputChanged {
                    input: "macOS SDK",
                    path: child,
                });
            }
            proofs.push(SdkEntryProof::File {
                path: child,
                snapshot: expected,
                digest,
            });
        } else if before.is_symlink() {
            hasher.update(b"symlink");
            let target =
                directory
                    .read_link(&name)
                    .map_err(|source| StaticPhpCliPlatformError::Io {
                        operation: "read macOS SDK symbolic link",
                        path: child.clone(),
                        source,
                    })?;
            validate_sdk_symlink(relative, &target, &child)?;
            budget.consume_bytes(target.as_os_str().as_encoded_bytes().len())?;
            hasher.update((target.as_os_str().as_encoded_bytes().len() as u64).to_be_bytes());
            hasher.update(target.as_os_str().as_encoded_bytes());
            let after = directory.symlink_metadata(&name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "reinspect macOS SDK symbolic link",
                    path: child.clone(),
                    source,
                }
            })?;
            if !after.is_symlink()
                || FileSnapshot::from_cap_metadata(&after)
                    != FileSnapshot::from_cap_metadata(&before)
            {
                return Err(StaticPhpCliPlatformError::InputChanged {
                    input: "macOS SDK",
                    path: child,
                });
            }
            proofs.push(SdkEntryProof::Symlink {
                path: child,
                snapshot: FileSnapshot::from_cap_metadata(&before),
                target,
            });
        } else {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input: "macOS SDK",
                path: child,
            });
        }
    }

    Ok(())
}

fn hash_open_sdk_file(
    file: &mut File,
    path: &Path,
    budget: &mut SdkIdentityBudget,
) -> Result<[u8; 32], StaticPhpCliPlatformError> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "read macOS SDK file",
                path: path.to_path_buf(),
                source,
            })?;
        if count == 0 {
            return Ok(hasher.finalize().into());
        }
        budget.consume_bytes(count)?;
        hasher.update(&buffer[..count]);
    }
}

enum SdkEntryProof {
    Directory {
        path: PathBuf,
        snapshot: DirectorySnapshot,
    },
    File {
        path: PathBuf,
        snapshot: FileSnapshot,
        digest: [u8; 32],
    },
    Symlink {
        path: PathBuf,
        snapshot: FileSnapshot,
        target: PathBuf,
    },
}

impl SdkEntryProof {
    fn validate(&self, root: &Dir) -> Result<(), StaticPhpCliPlatformError> {
        match self {
            Self::Directory { path, snapshot } => {
                let path_metadata = root.symlink_metadata(path).map_err(|source| {
                    StaticPhpCliPlatformError::Io {
                        operation: "revalidate macOS SDK directory",
                        path: path.clone(),
                        source,
                    }
                })?;
                let directory = root.open_dir_nofollow(path).map_err(|source| {
                    StaticPhpCliPlatformError::Io {
                        operation: "reopen retained macOS SDK directory",
                        path: path.clone(),
                        source,
                    }
                })?;
                let open_metadata =
                    directory
                        .dir_metadata()
                        .map_err(|source| StaticPhpCliPlatformError::Io {
                            operation: "revalidate retained macOS SDK directory",
                            path: path.clone(),
                            source,
                        })?;
                if path_metadata.is_symlink()
                    || DirectorySnapshot::from_cap_metadata(&path_metadata) != *snapshot
                    || DirectorySnapshot::from_cap_metadata(&open_metadata) != *snapshot
                {
                    return Err(sdk_input_changed(path));
                }
            }
            Self::File {
                path,
                snapshot,
                digest,
            } => {
                let path_metadata = root.symlink_metadata(path).map_err(|source| {
                    StaticPhpCliPlatformError::Io {
                        operation: "revalidate macOS SDK file",
                        path: path.clone(),
                        source,
                    }
                })?;
                let mut options = CapOpenOptions::new();
                options
                    .read(true)
                    .follow(FollowSymlinks::No)
                    .custom_flags(libc::O_NONBLOCK);
                let file = root
                    .open_with(path, &options)
                    .map(cap_std::fs::File::into_std)
                    .map_err(|source| StaticPhpCliPlatformError::Io {
                        operation: "reopen retained macOS SDK file",
                        path: path.clone(),
                        source,
                    })?;
                let open_metadata =
                    file.metadata()
                        .map_err(|source| StaticPhpCliPlatformError::Io {
                            operation: "revalidate retained macOS SDK file",
                            path: path.clone(),
                            source,
                        })?;
                if path_metadata.is_symlink()
                    || !path_metadata.is_file()
                    || FileSnapshot::from_cap_metadata(&path_metadata) != *snapshot
                    || FileSnapshot::from_metadata(&open_metadata) != *snapshot
                    || sdk_file_digest(&file, path)? != *digest
                {
                    return Err(sdk_input_changed(path));
                }
            }
            Self::Symlink {
                path,
                snapshot,
                target,
            } => {
                let path_metadata = root.symlink_metadata(path).map_err(|source| {
                    StaticPhpCliPlatformError::Io {
                        operation: "revalidate macOS SDK symbolic link",
                        path: path.clone(),
                        source,
                    }
                })?;
                let current_target =
                    root.read_link(path)
                        .map_err(|source| StaticPhpCliPlatformError::Io {
                            operation: "revalidate macOS SDK symbolic-link target",
                            path: path.clone(),
                            source,
                        })?;
                if !path_metadata.is_symlink()
                    || FileSnapshot::from_cap_metadata(&path_metadata) != *snapshot
                    || current_target != *target
                {
                    return Err(sdk_input_changed(path));
                }
            }
        }

        Ok(())
    }
}

fn sdk_file_digest(file: &File, path: &Path) -> Result<[u8; 32], StaticPhpCliPlatformError> {
    let mut file = file
        .try_clone()
        .map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "clone retained macOS SDK file",
            path: path.to_path_buf(),
            source,
        })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "rewind retained macOS SDK file",
            path: path.to_path_buf(),
            source,
        })?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(|source| StaticPhpCliPlatformError::Io {
        operation: "rehash retained macOS SDK file",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(hasher.finalize().into())
}

fn sdk_input_changed(path: &Path) -> StaticPhpCliPlatformError {
    StaticPhpCliPlatformError::InputChanged {
        input: "macOS SDK",
        path: path.to_path_buf(),
    }
}

fn hash_path(hasher: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn validate_sdk_symlink(
    parent: &Path,
    target: &Path,
    path: &Path,
) -> Result<(), StaticPhpCliPlatformError> {
    if target.is_absolute() {
        return Err(StaticPhpCliPlatformError::UnsafeInput {
            input: "macOS SDK symbolic link",
            path: path.to_path_buf(),
        });
    }
    let mut depth = parent.components().count();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth = depth.saturating_add(1),
            Component::ParentDir if depth > 0 => depth -= 1,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StaticPhpCliPlatformError::UnsafeInput {
                    input: "macOS SDK symbolic link",
                    path: path.to_path_buf(),
                });
            }
        }
    }

    Ok(())
}

/// A private, read-only copy of a host build executable (`clang`, etc.) with
/// its SHA-256 digest recorded.
///
/// The temporary copy stays on disk while this handle or any clone is alive.
/// Call [`Self::validate`] before and after invoking the executable to verify
/// it was not tampered with.
#[derive(Clone)]
struct CapturedBuildTool {
    inner: Arc<StagedExecutableInner>,
}

struct StagedExecutableInner {
    role: &'static str,
    source: PathBuf,
    directory: tempfile::TempDir,
    directory_file: File,
    directory_snapshot: FileSnapshot,
    path: PathBuf,
    file: File,
    snapshot: FileSnapshot,
    sha256: String,
}

impl CapturedBuildTool {
    /// Copies an absolute executable into private storage and records its exact content identity.
    fn capture(
        role: &'static str,
        source: impl AsRef<Path>,
    ) -> Result<Self, StaticPhpCliPlatformError> {
        let source = source.as_ref();
        let source_path = source.to_path_buf();
        let mut source_file = BoundRegularFile::open_tool(role, source)?;
        let source_sha256 = source_file.digest()?;
        let directory = tempfile::Builder::new()
            .prefix("ripht-platform-tool-")
            .tempdir()
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "create private platform-tool directory",
                path: source_path.clone(),
                source,
            })?;
        let file_name =
            source
                .file_name()
                .ok_or_else(|| StaticPhpCliPlatformError::UnsafeInput {
                    input: role,
                    path: source_path.clone(),
                })?;
        let path = directory.path().join(file_name);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o500)
            .open(&path)
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "create private platform-tool executable",
                path: path.clone(),
                source,
            })?;
        source_file
            .file
            .seek(SeekFrom::Start(0))
            .and_then(|_| io::copy(&mut source_file.file, &mut output))
            .and_then(|_| output.flush())
            .and_then(|_| output.sync_all())
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "stage private platform-tool executable",
                path: path.clone(),
                source,
            })?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).map_err(|source| {
            StaticPhpCliPlatformError::Io {
                operation: "restrict private platform-tool executable",
                path: path.clone(),
                source,
            }
        })?;
        source_file.validate_unchanged()?;

        let mut staged = BoundRegularFile::open_tool(role, &path)?;
        let staged_sha256 = staged.digest()?;
        staged.validate_unchanged()?;
        if staged_sha256 != source_sha256 {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: role,
                path: source.to_path_buf(),
            });
        }
        let snapshot = staged.snapshot;
        let file = staged.file;
        let (directory_file, directory_snapshot) =
            seal_private_tool_directory(&directory, &source_path)?;

        Ok(Self {
            inner: Arc::new(StagedExecutableInner {
                role,
                source: source.to_path_buf(),
                directory,
                directory_file,
                directory_snapshot,
                path,
                file,
                snapshot,
                sha256: source_sha256,
            }),
        })
    }

    /// Returns the caller-defined role used in diagnostics.
    fn role(&self) -> &'static str {
        self.inner.role
    }

    /// Returns the private executable path.
    fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the source path captured for diagnostics and process `argv[0]`.
    fn source(&self) -> &Path {
        &self.inner.source
    }

    /// Returns the SHA-256 digest of the captured executable bytes.
    fn sha256(&self) -> &str {
        &self.inner.sha256
    }

    /// Revalidates the retained file, private path identity, mode, and content digest.
    fn ensure_unchanged(&self) -> Result<(), StaticPhpCliPlatformError> {
        self.inner.validate_directory()?;
        let path_metadata = fs::symlink_metadata(&self.inner.path).map_err(|source| {
            StaticPhpCliPlatformError::Io {
                operation: "reinspect private platform-tool executable",
                path: self.inner.path.clone(),
                source,
            }
        })?;
        let open_metadata =
            self.inner
                .file
                .metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect retained platform-tool executable",
                    path: self.inner.path.clone(),
                    source,
                })?;
        if path_metadata.file_type().is_symlink()
            || FileSnapshot::from_metadata(&path_metadata) != self.inner.snapshot
            || FileSnapshot::from_metadata(&open_metadata) != self.inner.snapshot
        {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: self.inner.role,
                path: self.inner.path.clone(),
            });
        }
        let mut file =
            self.inner
                .file
                .try_clone()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "clone retained platform-tool executable",
                    path: self.inner.path.clone(),
                    source,
                })?;
        let digest = digest_file(&mut file, &self.inner.path)?;
        if digest != self.inner.sha256 {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: self.inner.role,
                path: self.inner.path.clone(),
            });
        }
        self.inner.validate_directory()?;

        Ok(())
    }
}

impl StagedExecutableInner {
    fn validate_directory(&self) -> Result<(), StaticPhpCliPlatformError> {
        let path = self.directory.path();
        let path_metadata =
            fs::symlink_metadata(path).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "reinspect private platform-tool directory",
                path: path.to_path_buf(),
                source,
            })?;
        let open_metadata =
            self.directory_file
                .metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect retained platform-tool directory",
                    path: path.to_path_buf(),
                    source,
                })?;
        if path_metadata.file_type().is_symlink()
            || !path_metadata.is_dir()
            || FileSnapshot::from_metadata(&path_metadata) != self.directory_snapshot
            || FileSnapshot::from_metadata(&open_metadata) != self.directory_snapshot
            || path_metadata.permissions().mode() & 0o777 != 0o500
        {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: "private platform-tool directory",
                path: path.to_path_buf(),
            });
        }

        Ok(())
    }
}

impl Drop for StagedExecutableInner {
    fn drop(&mut self) {
        let path_is_original = fs::symlink_metadata(self.directory.path())
            .map(|metadata| {
                FileSnapshot::from_metadata(&metadata).same_object(self.directory_snapshot)
            })
            .unwrap_or(false);
        if !path_is_original {
            self.directory.disable_cleanup(true);
        }
        let _ = self
            .directory_file
            .set_permissions(fs::Permissions::from_mode(0o700));
    }
}

fn seal_private_tool_directory(
    directory: &tempfile::TempDir,
    diagnostic_path: &Path,
) -> Result<(File, FileSnapshot), StaticPhpCliPlatformError> {
    let directory_file =
        File::open(directory.path()).map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "retain private platform-tool directory",
            path: diagnostic_path.to_path_buf(),
            source,
        })?;
    directory_file
        .set_permissions(fs::Permissions::from_mode(0o500))
        .map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "seal private platform-tool directory",
            path: diagnostic_path.to_path_buf(),
            source,
        })?;
    let path_metadata = match fs::symlink_metadata(directory.path()) {
        Ok(metadata) => metadata,
        Err(source) => {
            let _ = directory_file.set_permissions(fs::Permissions::from_mode(0o700));
            return Err(StaticPhpCliPlatformError::Io {
                operation: "inspect sealed platform-tool directory",
                path: diagnostic_path.to_path_buf(),
                source,
            });
        }
    };
    let open_metadata = match directory_file.metadata() {
        Ok(metadata) => metadata,
        Err(source) => {
            let _ = directory_file.set_permissions(fs::Permissions::from_mode(0o700));
            return Err(StaticPhpCliPlatformError::Io {
                operation: "inspect retained sealed platform-tool directory",
                path: diagnostic_path.to_path_buf(),
                source,
            });
        }
    };
    let snapshot = FileSnapshot::from_metadata(&path_metadata);
    if path_metadata.file_type().is_symlink()
        || !path_metadata.is_dir()
        || snapshot != FileSnapshot::from_metadata(&open_metadata)
        || path_metadata.permissions().mode() & 0o777 != 0o500
    {
        let _ = directory_file.set_permissions(fs::Permissions::from_mode(0o700));
        return Err(StaticPhpCliPlatformError::InputChanged {
            input: "private platform-tool directory",
            path: directory.path().to_path_buf(),
        });
    }

    Ok((directory_file, snapshot))
}

impl fmt::Debug for CapturedBuildTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CapturedBuildTool")
            .field("role", &self.inner.role)
            .field("source", &self.inner.source)
            .field("sha256", &self.inner.sha256)
            .finish_non_exhaustive()
    }
}

impl PartialEq for CapturedBuildTool {
    fn eq(&self, other: &Self) -> bool {
        self.inner.role == other.inner.role
            && self.inner.source == other.inner.source
            && self.inner.sha256 == other.inner.sha256
    }
}

impl Eq for CapturedBuildTool {}

fn digest_file(file: &mut File, path: &Path) -> Result<String, StaticPhpCliPlatformError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "rewind retained platform-tool executable",
            path: path.to_path_buf(),
            source,
        })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "read retained platform-tool executable",
                path: path.to_path_buf(),
                source,
            })?;
        if count == 0 {
            return Ok(format!("{:x}", hasher.finalize()));
        }
        hasher.update(&buffer[..count]);
    }
}

fn command_error(tool: &'static str, error: processkit::Error) -> StaticPhpCliPlatformError {
    let failure = if error.is_timeout() {
        StaticPhpCliPlatformCommandFailure::TimedOut
    } else if let Some(code) = error.code() {
        StaticPhpCliPlatformCommandFailure::Exited(code)
    } else if error.is_signalled() {
        StaticPhpCliPlatformCommandFailure::Signaled(error.signal())
    } else if error.is_not_found() {
        StaticPhpCliPlatformCommandFailure::NotFound
    } else {
        StaticPhpCliPlatformCommandFailure::Failed
    };
    let diagnostic = error
        .diagnostic()
        .map(str::to_owned)
        .unwrap_or_else(|| error.to_string());

    StaticPhpCliPlatformError::Command {
        tool,
        failure,
        diagnostic,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

impl FileSnapshot {
    fn same_object(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }

    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            links: metadata.nlink(),
            mode: metadata.mode(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }

    fn from_cap_metadata(metadata: &CapMetadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            links: metadata.nlink(),
            mode: metadata.mode(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }
}

struct BoundRegularFile {
    input: &'static str,
    path: PathBuf,
    file: File,
    snapshot: FileSnapshot,
    digest: Option<String>,
    parent: Option<BoundDirectory>,
}

impl BoundRegularFile {
    fn open_tool(tool: &'static str, path: &Path) -> Result<Self, StaticPhpCliPlatformError> {
        if !path.is_absolute() {
            return Err(StaticPhpCliPlatformError::ToolPathNotAbsolute {
                tool,
                path: path.to_path_buf(),
            });
        }
        let file = Self::open(tool, path, false, true)?;
        if file.snapshot.mode & 0o111 == 0 {
            return Err(StaticPhpCliPlatformError::ToolNotExecutable {
                tool,
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }

    fn open_input(input: &'static str, path: &Path) -> Result<Self, StaticPhpCliPlatformError> {
        Self::open(input, path, true, false)
    }

    fn open(
        input: &'static str,
        path: &Path,
        require_single_link: bool,
        bind_parent: bool,
    ) -> Result<Self, StaticPhpCliPlatformError> {
        let parent = if bind_parent {
            let parent = path
                .parent()
                .ok_or_else(|| StaticPhpCliPlatformError::UnsafeInput {
                    input,
                    path: path.to_path_buf(),
                })?;
            Some(BoundDirectory::open("platform tool directory", parent)?)
        } else {
            None
        };
        let before =
            fs::symlink_metadata(path).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "inspect platform input",
                path: path.to_path_buf(),
                source,
            })?;
        if !before.is_file()
            || before.file_type().is_symlink()
            || (require_single_link && before.nlink() != 1)
        {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input,
                path: path.to_path_buf(),
            });
        }

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "open platform input",
                path: path.to_path_buf(),
                source,
            })?;
        let opened = file
            .metadata()
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "inspect open platform input",
                path: path.to_path_buf(),
                source,
            })?;
        let after = fs::symlink_metadata(path).map_err(|source| StaticPhpCliPlatformError::Io {
            operation: "reinspect platform input",
            path: path.to_path_buf(),
            source,
        })?;
        let before = FileSnapshot::from_metadata(&before);
        let opened = FileSnapshot::from_metadata(&opened);
        let after = FileSnapshot::from_metadata(&after);
        if before != opened || opened != after || (require_single_link && opened.links != 1) {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input,
                path: path.to_path_buf(),
            });
        }

        Ok(Self {
            input,
            path: path.to_path_buf(),
            file,
            snapshot: opened,
            digest: None,
            parent,
        })
    }

    fn digest(&mut self) -> Result<String, StaticPhpCliPlatformError> {
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "rewind platform input",
                path: self.path.clone(),
                source,
            })?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count =
                self.file
                    .read(&mut buffer)
                    .map_err(|source| StaticPhpCliPlatformError::Io {
                        operation: "read platform input",
                        path: self.path.clone(),
                        source,
                    })?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        let digest = format!("{:x}", hasher.finalize());
        if let Some(expected) = &self.digest
            && expected != &digest
        {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: self.input,
                path: self.path.clone(),
            });
        }
        self.digest = Some(digest.clone());
        Ok(digest)
    }

    fn validate_unchanged(&mut self) -> Result<(), StaticPhpCliPlatformError> {
        if let Some(parent) = &self.parent {
            parent.validate_unchanged()?;
        }
        let path_metadata =
            fs::symlink_metadata(&self.path).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "reinspect platform input",
                path: self.path.clone(),
                source,
            })?;
        let open_metadata =
            self.file
                .metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect open platform input",
                    path: self.path.clone(),
                    source,
                })?;
        if path_metadata.file_type().is_symlink()
            || FileSnapshot::from_metadata(&path_metadata) != self.snapshot
            || FileSnapshot::from_metadata(&open_metadata) != self.snapshot
        {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: self.input,
                path: self.path.clone(),
            });
        }
        self.digest()?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DirectorySnapshot {
    device: u64,
    inode: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

impl DirectorySnapshot {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }

    fn from_cap_metadata(metadata: &CapMetadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }
}

struct BoundDirectory {
    input: &'static str,
    path: PathBuf,
    directory: Dir,
    snapshot: DirectorySnapshot,
}

impl BoundDirectory {
    fn open(input: &'static str, path: &Path) -> Result<Self, StaticPhpCliPlatformError> {
        let before =
            fs::symlink_metadata(path).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "inspect platform directory",
                path: path.to_path_buf(),
                source,
            })?;
        if !before.is_dir() || before.file_type().is_symlink() {
            return Err(StaticPhpCliPlatformError::InvalidSdkDirectory {
                path: path.to_path_buf(),
            });
        }
        let directory = Dir::open_ambient_dir(path, ambient_authority()).map_err(|source| {
            StaticPhpCliPlatformError::Io {
                operation: "open platform directory",
                path: path.to_path_buf(),
                source,
            }
        })?;
        let opened = directory
            .dir_metadata()
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "inspect open platform directory",
                path: path.to_path_buf(),
                source,
            })?;
        let before = DirectorySnapshot::from_metadata(&before);
        let opened = DirectorySnapshot::from_cap_metadata(&opened);
        if before != opened {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input,
                path: path.to_path_buf(),
            });
        }

        Ok(Self {
            input,
            path: path.to_path_buf(),
            directory,
            snapshot: opened,
        })
    }

    fn open_regular_file(
        &self,
        input: &'static str,
        relative: &Path,
    ) -> Result<BoundRegularFile, StaticPhpCliPlatformError> {
        let mut directory =
            self.directory
                .try_clone()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "clone platform directory",
                    path: self.path.clone(),
                    source,
                })?;
        let components = relative.components().collect::<Vec<_>>();
        if components.is_empty() {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input,
                path: self.path.clone(),
            });
        }

        for component in &components[..components.len() - 1] {
            let Component::Normal(name) = component else {
                return Err(StaticPhpCliPlatformError::UnsafeInput {
                    input,
                    path: self.path.join(relative),
                });
            };
            let before = directory.symlink_metadata(name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "inspect platform directory component",
                    path: self.path.join(relative),
                    source,
                }
            })?;
            if before.is_symlink() || !before.is_dir() {
                return Err(StaticPhpCliPlatformError::UnsafeInput {
                    input,
                    path: self.path.join(relative),
                });
            }
            let child =
                directory
                    .open_dir(name)
                    .map_err(|source| StaticPhpCliPlatformError::Io {
                        operation: "open platform directory component",
                        path: self.path.join(relative),
                        source,
                    })?;
            let opened = child
                .dir_metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "inspect open platform directory component",
                    path: self.path.join(relative),
                    source,
                })?;
            let after = directory.symlink_metadata(name).map_err(|source| {
                StaticPhpCliPlatformError::Io {
                    operation: "reinspect platform directory component",
                    path: self.path.join(relative),
                    source,
                }
            })?;
            if before.is_symlink()
                || after.is_symlink()
                || DirectorySnapshot::from_cap_metadata(&before)
                    != DirectorySnapshot::from_cap_metadata(&opened)
                || DirectorySnapshot::from_cap_metadata(&opened)
                    != DirectorySnapshot::from_cap_metadata(&after)
            {
                return Err(StaticPhpCliPlatformError::InputChanged {
                    input,
                    path: self.path.join(relative),
                });
            }
            directory = child;
        }

        let Component::Normal(name) = components[components.len() - 1] else {
            return Err(StaticPhpCliPlatformError::UnsafeInput {
                input,
                path: self.path.join(relative),
            });
        };
        let path = self.path.join(relative);
        let before =
            directory
                .symlink_metadata(name)
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "inspect platform input",
                    path: path.clone(),
                    source,
                })?;
        if !before.is_file() || before.is_symlink() || before.nlink() != 1 {
            return Err(StaticPhpCliPlatformError::UnsafeInput { input, path });
        }
        let mut options = CapOpenOptions::new();
        options
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK);
        let file = directory
            .open_with(name, &options)
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "open platform input",
                path: path.clone(),
                source,
            })?
            .into_std();
        let opened = file
            .metadata()
            .map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "inspect open platform input",
                path: path.clone(),
                source,
            })?;
        let after =
            directory
                .symlink_metadata(name)
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect platform input",
                    path: path.clone(),
                    source,
                })?;
        let before = FileSnapshot::from_cap_metadata(&before);
        let opened = FileSnapshot::from_metadata(&opened);
        let after = FileSnapshot::from_cap_metadata(&after);
        if before != opened || opened != after || opened.links != 1 {
            return Err(StaticPhpCliPlatformError::UnsafeInput { input, path });
        }

        Ok(BoundRegularFile {
            input,
            path,
            file,
            snapshot: opened,
            digest: None,
            parent: None,
        })
    }

    fn validate_unchanged(&self) -> Result<(), StaticPhpCliPlatformError> {
        let path_metadata =
            fs::symlink_metadata(&self.path).map_err(|source| StaticPhpCliPlatformError::Io {
                operation: "reinspect platform directory",
                path: self.path.clone(),
                source,
            })?;
        let open_metadata =
            self.directory
                .dir_metadata()
                .map_err(|source| StaticPhpCliPlatformError::Io {
                    operation: "reinspect open platform directory",
                    path: self.path.clone(),
                    source,
                })?;
        if path_metadata.file_type().is_symlink()
            || DirectorySnapshot::from_metadata(&path_metadata) != self.snapshot
            || DirectorySnapshot::from_cap_metadata(&open_metadata) != self.snapshot
        {
            return Err(StaticPhpCliPlatformError::InputChanged {
                input: self.input,
                path: self.path.clone(),
            });
        }
        Ok(())
    }
}

/// Returns the host target triple `static-php-cli` executes on for this
/// compiled binary (for example `aarch64-apple-darwin` or
/// `x86_64-unknown-linux-gnu`).
///
/// On Linux, execution follows the binary's compiled libc (`gnu` or `musl`).
pub fn execution_target() -> Result<RuntimeTargetTriple, HostTargetError> {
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
            return Err(HostTargetError::UnsupportedHost {
                architecture: architecture.to_string(),
                operating_system: operating_system.to_string(),
                family: family.to_string(),
                environment: environment.to_string(),
            });
        }
    };
    RuntimeTargetTriple::new(triple).map_err(|_| HostTargetError::UnsupportedHost {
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

/// Failure while naming the host `static-php-cli` runs on.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HostTargetError {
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
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ripht_runtime_manifest::RuntimeTargetTriple;
    use sha2::{Digest, Sha256};

    use super::{
        BoundDirectory, CapturedBuildTool, PlatformToolKind, SdkIdentityBudget,
        StaticPhpCliPlatformCommandFailure, StaticPhpCliPlatformError,
        StaticPhpCliPlatformExecution, StaticPhpCliPlatformInputs, StaticPhpCliPlatformTools,
        collect_static_php_cli_platform_inputs, compiler_resource_directory_with_limit,
        hash_sdk_directory, sdk_identity, sdk_identity_with_hook,
    };

    fn execution() -> StaticPhpCliPlatformExecution {
        StaticPhpCliPlatformExecution::new(Duration::from_secs(2), Duration::from_millis(100), 4096)
            .unwrap()
    }

    fn write_executable(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn linux_target() -> RuntimeTargetTriple {
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap()
    }

    fn macos_target() -> RuntimeTargetTriple {
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap()
    }

    fn macos_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("usr/bin/clang");
        let compiler_rt = root
            .path()
            .join("usr/lib/clang/1/lib/darwin/libclang_rt.osx.a");
        let sdk = root.path().join("xcrun.sdk");
        let compiler_script = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", compiler_rt.display());
        fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        fs::create_dir_all(compiler_rt.parent().unwrap()).unwrap();
        write_executable(&compiler, compiler_script.as_bytes());
        fs::write(compiler_rt, b"compiler-rt").unwrap();
        fs::create_dir_all(sdk.join("System/Library/CoreServices")).unwrap();
        fs::create_dir_all(sdk.join("usr/lib")).unwrap();
        fs::write(sdk.join("SDKSettings.json"), b"{\"Version\":\"1\"}").unwrap();
        fs::write(sdk.join("SDKSettings.plist"), b"sdk-settings").unwrap();
        fs::write(sdk.join("usr/lib/libSystem.tbd"), b"system-library").unwrap();
        fs::write(
            sdk.join("System/Library/CoreServices/SystemVersion.plist"),
            b"system-version",
        )
        .unwrap();
        (root, compiler, sdk)
    }

    /// Captures the fixture tools and runs the private compiler once, outside
    /// any deadline: macOS scans each newly written executable on its first
    /// exec, one at a time across the machine, which takes seconds under load.
    fn macos_tools(compiler: &Path, sdk: &Path) -> StaticPhpCliPlatformTools {
        let tools = StaticPhpCliPlatformTools::macos(compiler, sdk).unwrap();
        let PlatformToolKind::MacOs { compiler, .. } = &tools.kind else {
            panic!("expected macOS tools");
        };
        std::process::Command::new(compiler.path())
            .output()
            .unwrap();
        tools
    }

    fn sdk_fixture(path: &Path) {
        fs::create_dir_all(path.join("System/Library/CoreServices")).unwrap();
        fs::write(path.join("SDKSettings.json"), b"json").unwrap();
        fs::write(path.join("SDKSettings.plist"), b"plist").unwrap();
        fs::write(
            path.join("System/Library/CoreServices/SystemVersion.plist"),
            b"version",
        )
        .unwrap();
    }

    #[test]
    fn rejects_zero_and_unbounded_shutdown_grace() {
        for shutdown_grace in [Duration::ZERO, Duration::MAX] {
            let error =
                StaticPhpCliPlatformExecution::new(Duration::from_secs(1), shutdown_grace, 4096)
                    .unwrap_err();

            assert!(matches!(
                error,
                StaticPhpCliPlatformError::InvalidExecutionPolicy { .. }
            ));
        }
    }

    #[test]
    fn sdk_file_encoding_separates_adjacent_file_contents() {
        let first_sdk = tempfile::tempdir().unwrap();
        let second_sdk = tempfile::tempdir().unwrap();
        sdk_fixture(first_sdk.path());
        sdk_fixture(second_sdk.path());
        let second_frame = {
            let mut hasher_input = Vec::new();
            let path = Path::new("B");
            let bytes = path.as_os_str().as_encoded_bytes();
            hasher_input.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            hasher_input.extend_from_slice(bytes);
            hasher_input.extend_from_slice(b"file");
            hasher_input
        };
        fs::write(first_sdk.path().join("A"), []).unwrap();
        fs::write(first_sdk.path().join("B"), &second_frame).unwrap();
        fs::write(second_sdk.path().join("A"), &second_frame).unwrap();
        fs::write(second_sdk.path().join("B"), []).unwrap();

        let unframed_stream = |first: &[u8], second: &[u8]| {
            fn append_path(stream: &mut Vec<u8>, path: &Path) {
                let bytes = path.as_os_str().as_encoded_bytes();
                stream.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
                stream.extend_from_slice(bytes);
            }

            let mut stream = Vec::new();
            append_path(&mut stream, Path::new("A"));
            stream.extend_from_slice(b"file");
            stream.extend_from_slice(first);
            append_path(&mut stream, Path::new("B"));
            stream.extend_from_slice(b"file");
            stream.extend_from_slice(second);
            stream
        };
        assert_eq!(
            unframed_stream(&[], &second_frame),
            unframed_stream(&second_frame, &[])
        );
        assert_ne!(
            sdk_identity(first_sdk.path()).unwrap(),
            sdk_identity(second_sdk.path()).unwrap()
        );
    }

    #[test]
    fn sdk_identity_rejects_mutation_after_a_file_was_hashed() {
        let sdk = tempfile::tempdir().unwrap();
        sdk_fixture(sdk.path());

        let error = sdk_identity_with_hook(sdk.path(), || {
            fs::write(sdk.path().join("SDKSettings.json"), b"evil").unwrap();
        })
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPlatformError::InputChanged { .. }
        ));
    }

    #[test]
    fn sdk_scan_rejects_entry_limit_before_retaining_names() {
        let sdk = tempfile::tempdir().unwrap();
        sdk_fixture(sdk.path());
        let directory = BoundDirectory::open("macOS SDK", sdk.path()).unwrap();
        let mut hasher = Sha256::new();
        let mut budget = SdkIdentityBudget::new(u64::MAX, 0);
        let mut proofs = Vec::new();

        let error = hash_sdk_directory(
            &directory.directory,
            Path::new(""),
            &mut hasher,
            &mut budget,
            &mut proofs,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPlatformError::SdkIdentityLimit {
                entries: 0,
                bytes: u64::MAX,
            }
        ));
        assert!(proofs.is_empty());
    }

    #[test]
    fn compiler_resource_scan_rejects_entry_limit_before_collecting_all_names() {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("usr/bin/clang");
        fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        write_executable(&compiler, b"compiler");
        let resource_root = root.path().join("usr/lib/clang");
        fs::create_dir_all(resource_root.join("1")).unwrap();
        fs::create_dir_all(resource_root.join("2")).unwrap();

        let error = compiler_resource_directory_with_limit(&compiler, 1).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPlatformError::UnsafeInput {
                input: "compiler resource directory entry limit",
                ..
            }
        ));
    }

    #[test]
    fn captured_tool_rejects_private_path_replacement() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("compiler");
        write_executable(&source, b"original");
        let tool = CapturedBuildTool::capture("compiler", &source).unwrap();
        assert_eq!(
            fs::symlink_metadata(tool.inner.directory.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );

        tool.inner
            .directory_file
            .set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
        let displaced = tool.path().with_extension("original");
        fs::rename(tool.path(), &displaced).unwrap();
        write_executable(tool.path(), b"foreign");
        tool.inner
            .directory_file
            .set_permissions(fs::Permissions::from_mode(0o500))
            .unwrap();

        let error = tool.ensure_unchanged().unwrap_err();
        assert!(matches!(
            error,
            StaticPhpCliPlatformError::InputChanged { .. }
        ));

        tool.inner
            .directory_file
            .set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
        fs::remove_file(tool.path()).unwrap();
        fs::rename(displaced, tool.path()).unwrap();
        tool.inner
            .directory_file
            .set_permissions(fs::Permissions::from_mode(0o500))
            .unwrap();
    }

    #[test]
    fn captured_tool_does_not_clean_a_replacement_directory() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("compiler");
        write_executable(&source, b"original");
        let tool = CapturedBuildTool::capture("compiler", &source).unwrap();
        let staged_directory = tool.inner.directory.path().to_path_buf();
        let displaced_directory = staged_directory.with_extension("displaced");
        fs::rename(&staged_directory, &displaced_directory).unwrap();
        fs::create_dir(&staged_directory).unwrap();
        let marker = staged_directory.join("marker");
        fs::write(&marker, b"replacement").unwrap();

        let error = tool.ensure_unchanged().unwrap_err();
        assert!(matches!(
            error,
            StaticPhpCliPlatformError::InputChanged { .. }
        ));
        drop(tool);

        assert_eq!(fs::read(&marker).unwrap(), b"replacement");
        fs::remove_dir_all(&staged_directory).unwrap();
        fs::remove_dir_all(&displaced_directory).unwrap();
    }

    #[tokio::test]
    async fn linux_identity_hashes_exact_compiler_bytes() {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("compiler");
        write_executable(&compiler, b"compiler-bytes");
        let inputs = collect_static_php_cli_platform_inputs(
            &linux_target(),
            &StaticPhpCliPlatformTools::linux(&compiler).unwrap(),
            &execution(),
        )
        .await
        .unwrap();

        assert_eq!(
            inputs,
            StaticPhpCliPlatformInputs::Linux {
                compiler_sha256: format!("{:x}", Sha256::digest(b"compiler-bytes")),
            }
        );
    }

    #[tokio::test]
    async fn rejects_private_platform_tool_mutation() {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("compiler");
        write_executable(&compiler, b"compiler-bytes");
        let tools = StaticPhpCliPlatformTools::linux(&compiler).unwrap();
        let PlatformToolKind::Linux { compiler } = &tools.kind else {
            panic!("expected Linux tools");
        };
        fs::set_permissions(compiler.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(compiler.path(), b"foreign").unwrap();

        let error = collect_static_php_cli_platform_inputs(&linux_target(), &tools, &execution())
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPlatformError::InputChanged { .. }
        ));
    }

    #[tokio::test]
    async fn rejects_symlinked_compilers_and_hashes_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("compiler");
        let alias = root.path().join("alias");
        write_executable(&compiler, b"compiler");
        symlink(&compiler, &alias).unwrap();
        let symlink_error = StaticPhpCliPlatformTools::linux(&alias).unwrap_err();
        assert!(matches!(
            symlink_error,
            StaticPhpCliPlatformError::UnsafeInput { .. }
        ));

        fs::remove_file(&alias).unwrap();
        fs::hard_link(&compiler, &alias).unwrap();
        let hard_link_inputs = collect_static_php_cli_platform_inputs(
            &linux_target(),
            &StaticPhpCliPlatformTools::linux(&compiler).unwrap(),
            &execution(),
        )
        .await
        .unwrap();
        assert_eq!(
            hard_link_inputs,
            StaticPhpCliPlatformInputs::Linux {
                compiler_sha256: format!("{:x}", Sha256::digest(b"compiler")),
            }
        );
    }

    #[tokio::test]
    async fn rejects_relative_and_nonregular_tools() {
        let relative_error = StaticPhpCliPlatformTools::linux("compiler").unwrap_err();
        assert!(matches!(
            relative_error,
            StaticPhpCliPlatformError::ToolPathNotAbsolute { .. }
        ));

        // Inside a private directory: capture refuses a parent that changes
        // while it is opened, and the shared temporary directory changes
        // whenever another process creates an entry in it.
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("compiler");
        fs::create_dir(&directory).unwrap();
        let directory_error = StaticPhpCliPlatformTools::linux(directory).unwrap_err();
        assert!(matches!(
            directory_error,
            StaticPhpCliPlatformError::UnsafeInput { .. }
        ));
    }

    #[tokio::test]
    async fn macos_identity_changes_with_sdk_content() {
        let (root, compiler, sdk) = macos_fixture();
        let tools = macos_tools(&compiler, &sdk);
        let first = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap();
        fs::write(
            root.path().join("xcrun.sdk/usr/lib/libSystem.tbd"),
            b"changed",
        )
        .unwrap();
        let second = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap();

        let (
            StaticPhpCliPlatformInputs::MacOs {
                compiler_sha256: first_compiler,
                sdk_sha256: first_sdk,
                compiler_rt: first_compiler_rt,
                compiler_rt_sha256: first_compiler_rt_sha256,
            },
            StaticPhpCliPlatformInputs::MacOs {
                compiler_sha256: second_compiler,
                sdk_sha256: second_sdk,
                compiler_rt: second_compiler_rt,
                compiler_rt_sha256: second_compiler_rt_sha256,
            },
        ) = (first, second)
        else {
            panic!("expected macOS inputs");
        };
        assert_eq!(first_compiler, second_compiler);
        assert_eq!(first_compiler_rt, second_compiler_rt);
        assert_eq!(first_compiler_rt_sha256, second_compiler_rt_sha256);
        assert_ne!(first_sdk, second_sdk);
    }

    #[tokio::test]
    async fn macos_identity_accepts_safe_in_root_symlinks_and_hashes_targets() {
        let (_root, compiler, sdk) = macos_fixture();
        fs::write(sdk.join("usr/lib/libReplacement.tbd"), b"replacement").unwrap();
        symlink("libSystem.tbd", sdk.join("usr/lib/libAlias.tbd")).unwrap();
        let tools = macos_tools(&compiler, &sdk);
        let first = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap();
        fs::remove_file(sdk.join("usr/lib/libAlias.tbd")).unwrap();
        symlink("libReplacement.tbd", sdk.join("usr/lib/libAlias.tbd")).unwrap();
        let second = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap();

        let (
            StaticPhpCliPlatformInputs::MacOs {
                sdk_sha256: first, ..
            },
            StaticPhpCliPlatformInputs::MacOs {
                sdk_sha256: second, ..
            },
        ) = (first, second)
        else {
            panic!("expected macOS inputs");
        };
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn macos_identity_rejects_a_symlink_outside_the_sdk() {
        let (_root, compiler, sdk) = macos_fixture();
        symlink("../../../outside", sdk.join("usr/lib/libEscape.tbd")).unwrap();
        let tools = macos_tools(&compiler, &sdk);

        let error = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliPlatformError::UnsafeInput { .. }
        ));
    }

    #[tokio::test]
    async fn rejects_symlinked_sdk_identity_file() {
        let (root, compiler, sdk) = macos_fixture();
        let settings = root.path().join("xcrun.sdk/SDKSettings.json");
        let outside = root.path().join("outside.json");
        fs::write(&outside, b"outside").unwrap();
        fs::remove_file(&settings).unwrap();
        symlink(&outside, settings).unwrap();

        let error = collect_static_php_cli_platform_inputs(
            &macos_target(),
            &macos_tools(&compiler, &sdk),
            &execution(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StaticPhpCliPlatformError::UnsafeInput { .. }
        ));
    }

    #[tokio::test]
    async fn rejects_symlinked_compiler_rt() {
        let (root, compiler, sdk) = macos_fixture();
        let compiler_rt = root
            .path()
            .join("usr/lib/clang/1/lib/darwin/libclang_rt.osx.a");
        let outside = root.path().join("outside.a");
        fs::write(&outside, b"outside").unwrap();
        fs::remove_file(&compiler_rt).unwrap();
        symlink(&outside, compiler_rt).unwrap();

        let error = collect_static_php_cli_platform_inputs(
            &macos_target(),
            &macos_tools(&compiler, &sdk),
            &execution(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StaticPhpCliPlatformError::UnsafeInput { .. }
        ));
    }

    #[tokio::test]
    async fn source_replacement_after_construction_cannot_change_execution() {
        let (root, compiler, sdk) = macos_fixture();
        let tools = macos_tools(&compiler, &sdk);
        write_executable(&compiler, b"#!/bin/sh\nprintf /foreign/compiler-rt\n");

        let inputs = collect_static_php_cli_platform_inputs(&macos_target(), &tools, &execution())
            .await
            .unwrap();

        let StaticPhpCliPlatformInputs::MacOs { compiler_rt, .. } = inputs else {
            panic!("expected macOS inputs");
        };
        assert_eq!(
            compiler_rt,
            root.path()
                .join("usr/lib/clang/1/lib/darwin/libclang_rt.osx.a")
        );
    }

    #[tokio::test]
    async fn command_deadline_terminates_the_tool() {
        let (_root, compiler, sdk) = macos_fixture();
        write_executable(&compiler, b"#!/bin/sh\nsleep 5\n");
        let execution = StaticPhpCliPlatformExecution::new(
            Duration::from_millis(50),
            Duration::from_millis(20),
            4096,
        )
        .unwrap();

        let error = collect_static_php_cli_platform_inputs(
            &macos_target(),
            &StaticPhpCliPlatformTools::macos(compiler, sdk).unwrap(),
            &execution,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StaticPhpCliPlatformError::Command {
                failure: StaticPhpCliPlatformCommandFailure::TimedOut,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn rejects_unsupported_target_and_mismatched_tools() {
        let root = tempfile::tempdir().unwrap();
        let compiler = root.path().join("compiler");
        write_executable(&compiler, b"compiler");
        for linux in ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"] {
            let inputs = collect_static_php_cli_platform_inputs(
                &RuntimeTargetTriple::new(linux).unwrap(),
                &StaticPhpCliPlatformTools::linux(&compiler).unwrap(),
                &execution(),
            )
            .await
            .unwrap();
            assert!(
                matches!(inputs, StaticPhpCliPlatformInputs::Linux { .. }),
                "{linux}"
            );
        }
        let unsupported = RuntimeTargetTriple::new("x86_64-pc-windows-msvc").unwrap();
        let unsupported_error = collect_static_php_cli_platform_inputs(
            &unsupported,
            &StaticPhpCliPlatformTools::linux(&compiler).unwrap(),
            &execution(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            unsupported_error,
            StaticPhpCliPlatformError::UnsupportedTarget { .. }
        ));

        let mismatch_error = collect_static_php_cli_platform_inputs(
            &macos_target(),
            &StaticPhpCliPlatformTools::linux(compiler).unwrap(),
            &execution(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            mismatch_error,
            StaticPhpCliPlatformError::ToolTargetMismatch { .. }
        ));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires installed macOS developer tools"]
    async fn installed_macos_sdk_has_a_complete_content_identity() {
        let xcrun = Path::new("/usr/bin/xcrun");
        let output = std::process::Command::new(xcrun)
            .args(["--find", "clang"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let compiler = PathBuf::from(std::str::from_utf8(&output.stdout).unwrap().trim());
        let output = std::process::Command::new(xcrun)
            .args(["--sdk", "macosx", "--show-sdk-path"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let sdk = PathBuf::from(std::str::from_utf8(&output.stdout).unwrap().trim());
        let tools = StaticPhpCliPlatformTools::macos(compiler, sdk).unwrap();

        let inputs = collect_static_php_cli_platform_inputs(
            &macos_target(),
            &tools,
            &StaticPhpCliPlatformExecution::new(
                Duration::from_secs(30),
                Duration::from_secs(1),
                4096,
            )
            .unwrap(),
        )
        .await
        .unwrap();

        let StaticPhpCliPlatformInputs::MacOs {
            compiler_sha256,
            sdk_sha256,
            compiler_rt_sha256,
            ..
        } = inputs
        else {
            panic!("expected macOS inputs");
        };
        assert_eq!(compiler_sha256.len(), 64);
        assert_eq!(sdk_sha256.len(), 64);
        assert_eq!(compiler_rt_sha256.len(), 64);
    }
}
