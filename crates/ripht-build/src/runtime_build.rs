//! Assembling a complete PHP runtime generation before installing it into a store.
//!
//! A Ripht runtime generation directory holds everything needed to link and run
//! one PHP version: `prefix/` (headers, `libphp.a`, and link plan), `worker`
//! (`worker.exe` on Windows), `php` (on Unix), `notices/`, and four JSON
//! manifests (`ripht-recipe.json`, `ripht-build-lock.json`, `ripht-runtime.json`,
//! and `ripht-licenses.json`).
//!
//! [`BuildAssembly::assemble`] builds that directory from a finished
//! `static-php-cli` run, while [`BuildTree::from_prefix_artifact`] builds it
//! from a pre-staged prefix artifact (the only path on Windows).
//!
//! All assembly happens in a private scratch directory outside [`BuildStore`](crate::BuildStore),
//! without taking the store lock. That way long-running prefix probes do not
//! block `select`, `gc`, or `list`; only the final copy into the store in
//! [`BuildStore::install`](crate::BuildStore::install) holds the lock.
//!
//! # Worker executable
//!
//! The caller supplies the `worker` executable because it must already be
//! linked against the same `libphp.a` that ships in the generation. Assembly
//! checks that the worker is a non-empty regular executable file and records
//! its SHA-256 in `ripht-runtime.json`. [`BuildTree::from_prefix_artifact`]
//! also runs the copied worker to confirm its PHP version and loaded
//! extensions.
//!
//! # Runtime fingerprint
//!
//! `ripht-runtime.json` sets its runtime fingerprint to `sha256:` followed by
//! the build lock's SHA-256 digest. Standard Ripht workers read their runtime
//! identity from that file; custom workers should report the same fingerprint.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::{
    ArtifactReferenceError, LicenseManifestJsonError, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeProfileError, RuntimeProfileJsonError, RuntimeProfileMetadata, RuntimeProvenance,
    RuntimeSapi,
};
#[cfg(unix)]
use serde::Deserialize;
#[cfg(unix)]
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use thiserror::Error;

#[cfg(unix)]
use crate::spc_prefix::{copy_staged_prefix, read_verified, validate_ripht_worker};
#[cfg(windows)]
use crate::tree_identity::TreeIdentityError;
#[cfg(unix)]
use crate::{
    BuildStoreError, StaticPhpCliPlatformInputs, StaticPhpCliPrefix, StaticPhpCliPrefixError,
    StaticPhpCliPrefixIdentity, StaticPhpCliProbeExecution, StaticPhpCliProvider,
    materialize_static_php_cli_prefix_with_execution, read_static_php_cli_output,
};
use crate::{
    ProviderOutputError, RuntimeBuildLock, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError,
    RuntimeRecipe, RuntimeRecipeError, RuntimeRecipeJsonError, StaticPhpCliLicenseError,
    StaticPhpCliOutputReadError, ingest_static_php_cli_licenses,
};
#[cfg(windows)]
use crate::{RuntimeBuildLockRecipeError, RuntimeProbeError};

/// The scratch directory name prefix.
const SCRATCH_PREFIX: &str = ".ripht-build-";

/// The generation tree's file names and directories.
pub(crate) const RECIPE_FILE: &str = "ripht-recipe.json";
const BUILD_LOCK_FILE: &str = "ripht-build-lock.json";
const RUNTIME_FILE: &str = "ripht-runtime.json";
const LICENSES_FILE: &str = "ripht-licenses.json";
const NOTICES_DIRECTORY: &str = "notices";
const PREFIX_DIRECTORY: &str = "prefix";
#[cfg(unix)]
pub(crate) const WORKER_FILE: &str = "worker";
/// A Windows generation's worker, which is also its PHP binary.
#[cfg(windows)]
pub(crate) const WORKER_FILE: &str = "worker.exe";
#[cfg(unix)]
const PHP_FILE: &str = "php";

#[cfg(unix)]
const STAGE_FILE: &str = "stage.json";
#[cfg(unix)]
const STAGED_PREFIX: &str = "php";
const PROVIDER_LICENSES: &str = "provider-licenses";

/// The directory of a Windows prefix artifact that holds its recipe and build lock.
#[cfg(windows)]
pub(crate) const WINDOWS_PROVENANCE_DIRECTORY: &str = "ripht";
/// The build lock's name in a Windows prefix artifact.
#[cfg(windows)]
pub(crate) const WINDOWS_BUILD_LOCK_FILE: &str = "build-lock.json";
/// The largest recipe or build lock a Windows prefix artifact may carry.
#[cfg(windows)]
const MAX_PROVENANCE_BYTES: u64 = 8 * 1024 * 1024;

#[cfg(unix)]
#[derive(Deserialize)]
struct StageMetadata<'a> {
    identity: StaticPhpCliPrefixIdentity,
    #[serde(borrow)]
    build_lock: &'a RawValue,
}

/// Inputs needed to assemble one PHP runtime generation from a finished
/// `static-php-cli` build.
///
/// Every input path must already exist and is treated as read-only:
/// [`Self::assemble`] reads `provider_output`, `license_export`, and `worker`,
/// and writes only inside a fresh `.ripht-build-*` scratch directory under
/// `scratch`.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub struct BuildAssembly<'a> {
    /// Recipe the `static-php-cli` run was built from.
    pub recipe: &'a RuntimeRecipe,

    /// Pinned `static-php-cli` executable that produced the output.
    pub provider: &'a StaticPhpCliProvider,

    /// Compiler, SDK, and runtime archive digests used during the build.
    pub platform: &'a StaticPhpCliPlatformInputs,

    /// Workspace directory written by `static-php-cli` (`buildroot/`,
    /// `downloads/`, and `source/php-src/`).
    pub provider_output: &'a Path,

    /// Directory written by `static-php-cli dump-license`.
    pub license_export: &'a Path,

    /// Pre-built Ripht worker executable linked against this PHP build.
    pub worker: &'a Path,

    /// Existing scratch directory outside the store. Assembly creates a
    /// temporary `.ripht-build-*` subdirectory here and deletes it when the
    /// returned [`BuildTree`] drops or if assembly fails.
    pub scratch: &'a Path,

    /// Timeout and output limits for probing the staged `bin/php` binary.
    pub probe: StaticPhpCliProbeExecution,
}

/// An assembled PHP runtime generation sitting in temporary scratch storage,
/// ready to be passed to [`BuildStore::install`](crate::BuildStore::install).
///
/// Dropping this value deletes its temporary `.ripht-build-*` scratch directory.
/// If the process is killed before drop, that directory remains in the caller's
/// scratch location and never pollutes the build store.
#[derive(Debug)]
pub struct BuildTree {
    path: PathBuf,
    build_lock_sha256: String,
    _scratch: TempDir,
}

impl BuildTree {
    /// Assembles a runtime generation from a trusted, pre-staged static PHP
    /// prefix artifact.
    ///
    /// Expects `artifact` to contain `ripht-recipe.json`, `stage.json`, the
    /// staged `php/` prefix, and `provider-licenses/`. Copies the prefix into
    /// `scratch`, verifies its recorded digests, and executes both `bin/php`
    /// and the copied `worker` to verify their PHP version and loaded
    /// extensions. Only pass artifacts and binaries from builds you trust.
    #[cfg(unix)]
    pub fn from_prefix_artifact(
        artifact: &Path,
        worker: &Path,
        scratch: &Path,
    ) -> Result<Self, RuntimeAssemblyError> {
        let worker_bytes = read_worker(worker)?;
        let recipe_path = artifact.join(RECIPE_FILE);
        let recipe_bytes = read_verified(&recipe_path)?;
        let recipe_text = std::str::from_utf8(&recipe_bytes).map_err(|error| {
            io_error("decode", &recipe_path)(io::Error::new(io::ErrorKind::InvalidData, error))
        })?;
        let recipe = RuntimeRecipe::from_json(recipe_text)?;

        let stage_path = artifact.join(STAGE_FILE);
        let stage_bytes = read_verified(&stage_path)?;
        let stage: StageMetadata<'_> = serde_json::from_slice(&stage_bytes).map_err(|source| {
            RuntimeAssemblyError::StageMetadata {
                path: stage_path,
                source,
            }
        })?;
        let build_lock = RuntimeBuildLock::from_json(stage.build_lock.get())?;

        let (scratch, tree) = scratch_tree(scratch)?;
        let prefix_path = tree.join(PREFIX_DIRECTORY);
        copy_staged_prefix(&artifact.join(STAGED_PREFIX), &prefix_path)?;
        let prefix = StaticPhpCliPrefix::open(&recipe, &build_lock, &prefix_path, &stage.identity)?;

        let tree = finish_generation(
            &recipe,
            &build_lock,
            prefix.patched_files_sha256(),
            prefix.link_plan_sha256(),
            &artifact.join(PROVIDER_LICENSES),
            &worker_bytes,
            scratch,
            tree,
        )?;
        validate_ripht_worker(&recipe, &build_lock, &tree.path().join(WORKER_FILE)).map_err(
            |source| RuntimeAssemblyError::WorkerProbe {
                path: worker.to_path_buf(),
                source,
            },
        )?;

        Ok(tree)
    }

    /// Assembles a runtime generation from a trusted Windows PHP prefix artifact.
    ///
    /// Expects `artifact` to contain `include\`, `lib\` (with its link plan),
    /// `ripht\ripht-recipe.json`, `ripht\build-lock.json`, and
    /// `provider-licenses\`. Copies `include\` and `lib\` into `scratch`,
    /// checks the link plan against the recipe and build lock, and runs the
    /// copied `worker` `.exe` to confirm its PHP version and loaded extensions.
    /// Only pass artifacts and binaries from builds you trust.
    #[cfg(windows)]
    pub fn from_prefix_artifact(
        artifact: &Path,
        worker: &Path,
        scratch: &Path,
    ) -> Result<Self, RuntimeAssemblyError> {
        let worker_bytes = read_worker(worker)?;
        let provenance = artifact.join(WINDOWS_PROVENANCE_DIRECTORY);
        let recipe = RuntimeRecipe::from_json(&read_provenance(&provenance.join(RECIPE_FILE))?)?;
        let build_lock = RuntimeBuildLock::from_json(&read_provenance(
            &provenance.join(WINDOWS_BUILD_LOCK_FILE),
        )?)?;
        build_lock.validate_recipe(&recipe)?;

        let (scratch, tree) = scratch_tree(scratch)?;
        let prefix = tree.join(PREFIX_DIRECTORY);
        for directory in ["include", "lib"] {
            let destination = prefix.join(directory);
            fs::create_dir_all(&destination).map_err(io_error("create", &destination))?;
            crate::tree_identity::copy_tree(
                &artifact.join(directory),
                &destination,
                &crate::publication::IDENTITY_LIMITS,
            )
            .map_err(RuntimeAssemblyError::PrefixCopy)?;
        }
        let (link_plan_sha256, patched_files_sha256) =
            validate_windows_prefix(&recipe, &build_lock, &prefix)?;

        let tree = finish_generation(
            &recipe,
            &build_lock,
            &patched_files_sha256,
            &link_plan_sha256,
            &artifact.join(PROVIDER_LICENSES),
            &worker_bytes,
            scratch,
            tree,
        )?;
        crate::runtime_probe::probe_ripht_worker(
            &recipe,
            &build_lock,
            &tree.path().join(WORKER_FILE),
        )
        .map_err(|source| RuntimeAssemblyError::WorkerProbe {
            path: worker.to_path_buf(),
            source,
        })?;

        Ok(tree)
    }

    /// Returns the assembled generation directory ready for
    /// [`BuildStore::install`](crate::BuildStore::install).
    ///
    /// Contains `prefix/`, `worker` (`worker.exe` on Windows), `notices/`,
    /// the four `ripht-*.json` manifests, and `php` on Unix.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the SHA-256 digest of the [`RuntimeBuildLock`] for this tree.
    pub fn build_lock_sha256(&self) -> &str {
        &self.build_lock_sha256
    }
}

/// Errors returned when a runtime generation tree cannot be assembled.
///
/// Any failure cleans up scratch storage and leaves the build store untouched.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeAssemblyError {
    /// The recipe is invalid.
    #[error(transparent)]
    Recipe(#[from] RuntimeRecipeError),

    /// The recipe could not be read as JSON or serialized.
    #[error(transparent)]
    RecipeJson(#[from] RuntimeRecipeJsonError),

    /// The provider output is malformed, tampered with, or belongs to another
    /// recipe.
    #[error(transparent)]
    ProviderOutput(#[from] StaticPhpCliOutputReadError),

    /// The provider output cannot be bound into a build lock for this provider
    /// and recipe.
    #[error(transparent)]
    BuildLock(#[from] ProviderOutputError),

    /// The build lock could not be serialized.
    #[error(transparent)]
    BuildLockJson(#[from] RuntimeBuildLockJsonError),

    /// The staging tool's metadata is not a prefix identity and build lock.
    #[cfg(unix)]
    #[error("invalid staging metadata {}: {source}", path.display())]
    StageMetadata {
        /// The metadata file.
        path: PathBuf,
        /// The JSON decoding failure.
        #[source]
        source: serde_json::Error,
    },

    /// The prefix could not be materialized, or the staged PHP failed its probe,
    /// for example by loading an extension outside the build lock's closure.
    #[cfg(unix)]
    #[error(transparent)]
    Prefix(#[from] StaticPhpCliPrefixError),

    /// A recipe or build lock the Windows prefix artifact must carry is missing.
    #[cfg(windows)]
    #[error("PHP prefix file {} does not exist", path.display())]
    PrefixFileMissing {
        /// The missing file.
        path: PathBuf,
    },

    /// A Windows prefix artifact's recipe or build lock is not a regular file
    /// with one link, or is larger than a build lock can be.
    #[cfg(windows)]
    #[error("PHP prefix file {} is not a regular file of at most {MAX_PROVENANCE_BYTES} bytes", path.display())]
    PrefixFileUnsafe {
        /// The refused file.
        path: PathBuf,
    },

    /// The Windows prefix artifact's build lock was resolved for another recipe.
    #[cfg(windows)]
    #[error(transparent)]
    PrefixBuildLock(#[from] RuntimeBuildLockRecipeError),

    /// The Windows prefix's `include\` or `lib\` could not be copied: it holds
    /// a link, an unsupported name, or more than a generation may.
    #[cfg(windows)]
    #[error("failed to copy the PHP prefix: {0}")]
    PrefixCopy(#[source] TreeIdentityError),

    /// The copied Windows prefix fails the static-prefix contract: its embed
    /// library, a header, its PHP release, or its link plan.
    #[cfg(windows)]
    #[error("invalid PHP prefix {}: {detail}", path.display())]
    PrefixContract {
        /// The copied prefix.
        path: PathBuf,
        /// The contract's refusal.
        detail: String,
    },

    /// The link plan's source identity does not name this prefix's recipe,
    /// build lock, or provider.
    #[cfg(windows)]
    #[error("the PHP prefix link plan's {field} does not match its recipe and build lock")]
    PrefixSourceMismatch {
        /// The `source_inputs` field that differs, or `source_inputs` when the plan
        /// records none.
        field: &'static str,
    },

    /// The worker path does not exist.
    #[error("worker {} does not exist", path.display())]
    WorkerMissing {
        /// The path that was supplied.
        path: PathBuf,
    },

    /// The worker path is not a regular file.
    #[error("worker {} is not a regular file", path.display())]
    WorkerNotRegular {
        /// The path that was supplied.
        path: PathBuf,
    },

    /// The worker file has no execute permission, or on Windows no `.exe` name.
    #[error("worker {} is not executable", path.display())]
    WorkerNotExecutable {
        /// The path that was supplied.
        path: PathBuf,
    },

    /// The worker file is empty.
    #[error("worker {} is empty", path.display())]
    WorkerEmpty {
        /// The path that was supplied.
        path: PathBuf,
    },

    /// The staged Ripht worker did not report the required version and extensions.
    #[error(
        "worker {} failed the staged PHP check: {source}. Build ripht against the artifact's PHP prefix and pass that binary",
        path.display()
    )]
    #[cfg(unix)]
    WorkerProbe {
        /// The worker path that was supplied.
        path: PathBuf,
        /// The executable or runtime probe failure.
        #[source]
        source: StaticPhpCliPrefixError,
    },

    /// The staged Ripht worker did not report the required version and extensions.
    #[cfg(windows)]
    #[error(
        "worker {} failed the staged PHP check: {source}. Build ripht against the artifact's PHP prefix and pass that binary",
        path.display()
    )]
    WorkerProbe {
        /// The worker path that was supplied.
        path: PathBuf,
        /// The runtime probe failure.
        #[source]
        source: RuntimeProbeError,
    },

    /// A generation-relative artifact reference is invalid.
    #[error(transparent)]
    ArtifactReference(#[from] ArtifactReferenceError),

    /// The runtime profile is invalid.
    #[error(transparent)]
    Profile(#[from] RuntimeProfileError),

    /// The runtime profile could not be serialized.
    #[error(transparent)]
    ProfileJson(#[from] RuntimeProfileJsonError),

    /// The runtime profile does not describe the resolved build lock.
    #[error(transparent)]
    BuildLockProfile(#[from] RuntimeBuildLockProfileError),

    /// The provider license export is missing, incomplete, or does not match the
    /// build lock.
    #[error(transparent)]
    Licenses(#[from] StaticPhpCliLicenseError),

    /// The license manifest could not be serialized.
    #[error(transparent)]
    LicenseJson(#[from] LicenseManifestJsonError),

    /// A filesystem operation failed.
    #[error("failed to {operation} {}: {source}", path.display())]
    Io {
        /// The operation that failed.
        operation: &'static str,

        /// The path involved.
        path: PathBuf,

        /// The operating-system failure.
        #[source]
        source: io::Error,
    },
}

/// Errors returned by [`BuildStore::build`](crate::BuildStore::build).
#[cfg(unix)]
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildError<E> {
    /// Assembly failed before touching the store.
    #[error(transparent)]
    Assembly(#[from] RuntimeAssemblyError),

    /// The assembled tree was rejected or could not be installed into the store.
    #[error(transparent)]
    Store(#[from] BuildStoreError<E>),
}

impl RuntimeAssemblyError {
    /// All stable `error.code` values that [`Self::code`] can return.
    pub const ALL_CODES: &[&'static str] = &[
        "license_invalid",
        "prefix_invalid",
        "provider_output_invalid",
        "recipe_invalid",
        "runtime_build_failed",
        "worker_invalid",
    ];

    /// Returns the stable `snake_case` error code emitted by `ripht` as `error.code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Recipe(_) | Self::RecipeJson(_) => "recipe_invalid",
            Self::ProviderOutput(_) | Self::BuildLock(_) => "provider_output_invalid",
            #[cfg(unix)]
            Self::Prefix(_) | Self::StageMetadata { .. } => "prefix_invalid",
            #[cfg(windows)]
            Self::PrefixFileMissing { .. }
            | Self::PrefixFileUnsafe { .. }
            | Self::PrefixBuildLock(_)
            | Self::PrefixCopy(_)
            | Self::PrefixContract { .. }
            | Self::PrefixSourceMismatch { .. } => "prefix_invalid",
            Self::WorkerMissing { .. }
            | Self::WorkerNotRegular { .. }
            | Self::WorkerNotExecutable { .. }
            | Self::WorkerEmpty { .. }
            | Self::WorkerProbe { .. } => "worker_invalid",
            Self::Licenses(_) | Self::LicenseJson(_) => "license_invalid",
            Self::BuildLockJson(_)
            | Self::ArtifactReference(_)
            | Self::Profile(_)
            | Self::ProfileJson(_)
            | Self::BuildLockProfile(_)
            | Self::Io { .. } => "runtime_build_failed",
        }
    }
}

#[cfg(unix)]
impl<E> RuntimeBuildError<E> {
    /// Returns the stable `snake_case` error code of the underlying assembly or
    /// store failure.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Assembly(error) => error.code(),
            Self::Store(error) => error.code(),
        }
    }
}

#[cfg(unix)]
impl BuildAssembly<'_> {
    /// Assembles the runtime generation tree inside a private scratch directory.
    ///
    /// Validates the worker executable and `static-php-cli` output, creates the
    /// [`RuntimeBuildLock`], materializes and probes the static PHP prefix,
    /// copies `bin/php` and `worker`, ingests license notices, and writes the
    /// recipe, build lock, runtime profile, and license manifest. Any error
    /// deletes the scratch directory.
    pub fn assemble(&self) -> Result<BuildTree, RuntimeAssemblyError> {
        let worker = read_worker(self.worker)?;

        self.recipe.validate()?;

        let output = read_static_php_cli_output(self.recipe, self.provider_output)?;
        let build_lock = self.provider.build_lock(self.recipe, output)?;
        let (scratch, tree) = scratch_tree(self.scratch)?;
        let materialized = scratch.path().join("materialized");
        fs::create_dir(&materialized).map_err(io_error("create", &materialized))?;

        // Materialization leaves its lock beside the prefix, outside the generation.
        let prefix = materialize_static_php_cli_prefix_with_execution(
            self.recipe,
            &build_lock,
            self.provider_output,
            &materialized.join(PREFIX_DIRECTORY),
            self.platform,
            &self.probe,
        )?;
        let prefix_destination = tree.join(PREFIX_DIRECTORY);

        fs::rename(prefix.path(), &prefix_destination)
            .map_err(io_error("move the prefix to", &prefix_destination))?;

        finish_generation(
            self.recipe,
            &build_lock,
            prefix.patched_files_sha256(),
            prefix.link_plan_sha256(),
            self.license_export,
            &worker,
            scratch,
            tree,
        )
    }
}

fn scratch_tree(root: &Path) -> Result<(TempDir, PathBuf), RuntimeAssemblyError> {
    // License export paths must be free of symlink components.
    let root = fs::canonicalize(root).map_err(io_error("resolve", root))?;
    let scratch = tempfile::Builder::new()
        .prefix(SCRATCH_PREFIX)
        .tempdir_in(&root)
        .map_err(io_error("create a scratch directory in", &root))?;
    let tree = scratch.path().join("generation");
    fs::create_dir(&tree).map_err(io_error("create", &tree))?;

    Ok((scratch, tree))
}

/// Writes the worker, profile, notices, and manifests beside the generation's
/// `prefix/`. `source_digest` and `link_plan_digest` are the prefix's patched
/// php-src and link plan digests.
#[expect(
    clippy::too_many_arguments,
    reason = "each input is a distinct part of the generation"
)]
fn finish_generation(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    source_digest: &str,
    link_plan_digest: &str,
    license_export: &Path,
    worker: &[u8],
    scratch: TempDir,
    tree: PathBuf,
) -> Result<BuildTree, RuntimeAssemblyError> {
    let build_lock_sha256 = build_lock.sha256()?;
    let (php_file, php_sha256) = write_php_entry(&tree, worker)?;
    write_file(&tree.join(WORKER_FILE), worker, 0o755)?;

    let metadata = RuntimeProfileMetadata::new(
        runtime_fingerprint(&build_lock_sha256),
        &build_lock_sha256,
        recipe.php_version(),
        RuntimeSapi::Embed,
        recipe.thread_model(),
        recipe.target().clone(),
        build_lock.resolved_extensions().clone(),
        RuntimeArtifacts::new(PREFIX_DIRECTORY, WORKER_FILE, php_file)?,
        RuntimeArtifactDigests::new(sha256_hex(worker), php_sha256)?,
        RuntimeProvenance::new(build_lock.provider().provider())?
            .with_provider_version(build_lock.provider().version())?
            .with_source_digest(source_digest)?
            .with_link_plan_digest(link_plan_digest)?,
    )?;

    build_lock.validate_runtime_profile(recipe, &metadata)?;

    let licenses = ingest_static_php_cli_licenses(
        build_lock,
        &metadata,
        license_export,
        &tree.join(NOTICES_DIRECTORY),
    )?;

    write_file(&tree.join(RECIPE_FILE), recipe.to_json()?.as_bytes(), 0o644)?;
    write_file(
        &tree.join(BUILD_LOCK_FILE),
        build_lock.to_json()?.as_bytes(),
        0o644,
    )?;
    write_file(
        &tree.join(RUNTIME_FILE),
        metadata.to_json()?.as_bytes(),
        0o644,
    )?;
    write_file(
        &tree.join(LICENSES_FILE),
        licenses.to_json()?.as_bytes(),
        0o644,
    )?;

    Ok(BuildTree {
        path: tree,
        build_lock_sha256,
        _scratch: scratch,
    })
}

/// Copies the prefix's `bin/php` to the generation's `php`, returning that
/// name and the copy's digest.
#[cfg(unix)]
fn write_php_entry(
    tree: &Path,
    _worker: &[u8],
) -> Result<(&'static str, String), RuntimeAssemblyError> {
    let php_path = tree.join(PREFIX_DIRECTORY).join("bin/php");
    let php = fs::read(&php_path).map_err(io_error("read", &php_path))?;

    write_file(&tree.join(PHP_FILE), &php, 0o755)?;
    Ok((PHP_FILE, sha256_hex(&php)))
}

/// A Windows generation's PHP binary is its worker, so nothing is written.
#[cfg(windows)]
fn write_php_entry(
    _tree: &Path,
    worker: &[u8],
) -> Result<(&'static str, String), RuntimeAssemblyError> {
    Ok((WORKER_FILE, sha256_hex(worker)))
}

/// Validates the copied Windows `prefix` against the static-prefix contract and
/// its link plan's source identity against `recipe` and `build_lock`, returning
/// the plan's digest and its patched php-src digest.
#[cfg(windows)]
fn validate_windows_prefix(
    recipe: &RuntimeRecipe,
    build_lock: &RuntimeBuildLock,
    prefix: &Path,
) -> Result<(String, String), RuntimeAssemblyError> {
    let target = recipe.target();
    let (os, arch, env) = (
        target.os().unwrap_or_default(),
        target.arch(),
        target.environment().unwrap_or_default(),
    );
    let contract = |detail| RuntimeAssemblyError::PrefixContract {
        path: prefix.to_path_buf(),
        detail,
    };
    ripht_runtime_manifest::validate_runtime_prefix(
        prefix,
        os,
        arch,
        env,
        ripht_runtime_manifest::query_libs,
    )
    .map_err(contract)?;
    let plan = ripht_runtime_manifest::inspect_link_plan(
        os,
        arch,
        env,
        prefix,
        &prefix.join("lib").join(ripht_runtime_manifest::LINK_PLAN),
    )
    .map_err(contract)?;
    let source = plan
        .source_inputs()
        .ok_or(RuntimeAssemblyError::PrefixSourceMismatch {
            field: "source_inputs",
        })?;
    let build_lock_sha256 = build_lock.sha256()?;
    for (field, matches) in [
        ("php_version", source.php_version() == recipe.php_version()),
        (
            "build_lock_sha256",
            source.build_lock_sha256() == Some(build_lock_sha256.as_str()),
        ),
        (
            "staticphp_builder_sha256",
            source.staticphp_builder_sha256() == Some(build_lock.provider().executable_sha256()),
        ),
    ] {
        if !matches {
            return Err(RuntimeAssemblyError::PrefixSourceMismatch { field });
        }
    }

    Ok((
        plan.sha256().to_string(),
        source.patched_files_sha256().to_string(),
    ))
}

/// Reads a recipe or build lock from a Windows prefix artifact: a regular file
/// with one link, read through the handle that was checked.
#[cfg(windows)]
fn read_provenance(path: &Path) -> Result<String, RuntimeAssemblyError> {
    use std::io::Read as _;

    let unsafe_file = || RuntimeAssemblyError::PrefixFileUnsafe {
        path: path.to_path_buf(),
    };
    let file = match crate::windows_file::open_nofollow(path) {
        Ok(file) => file,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(RuntimeAssemblyError::PrefixFileMissing {
                path: path.to_path_buf(),
            });
        }
        Err(source) => return Err(io_error("open", path)(source)),
    };
    let metadata = crate::windows_file::file_metadata(&file).map_err(io_error("inspect", path))?;
    if !crate::windows_file::is_single_regular_file(&metadata)
        || metadata.len() > MAX_PROVENANCE_BYTES
    {
        return Err(unsafe_file());
    }
    let mut text = String::new();
    file.take(MAX_PROVENANCE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(io_error("read", path))?;
    if text.len() as u64 > MAX_PROVENANCE_BYTES {
        return Err(unsafe_file());
    }

    Ok(text)
}

/// The profile's runtime fingerprint for a build lock.
fn runtime_fingerprint(build_lock_sha256: &str) -> String {
    format!("sha256:{build_lock_sha256}")
}

/// Reads the worker after checking that it is a non-empty, executable, regular
/// file.
fn read_worker(path: &Path) -> Result<Vec<u8>, RuntimeAssemblyError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(RuntimeAssemblyError::WorkerMissing {
                path: path.to_path_buf(),
            });
        }
        Err(source) => return Err(io_error("inspect", path)(source)),
    };

    if !metadata.is_file() {
        return Err(RuntimeAssemblyError::WorkerNotRegular {
            path: path.to_path_buf(),
        });
    }

    if !is_executable(path, &metadata) {
        return Err(RuntimeAssemblyError::WorkerNotExecutable {
            path: path.to_path_buf(),
        });
    }

    let bytes = fs::read(path).map_err(io_error("read", path))?;

    if bytes.is_empty() {
        return Err(RuntimeAssemblyError::WorkerEmpty {
            path: path.to_path_buf(),
        });
    }

    Ok(bytes)
}

#[cfg(unix)]
fn is_executable(_path: &Path, metadata: &fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

/// Windows runs a file by its `.exe` name.
#[cfg(windows)]
fn is_executable(path: &Path, _metadata: &fs::Metadata) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

/// Creates `path`, which must not exist, with `bytes` and exactly `mode`.
#[cfg(unix)]
fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), RuntimeAssemblyError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(io_error("create", path))?;

    file.write_all(bytes).map_err(io_error("write", path))?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(io_error("set the mode of", path))
}

/// Creates `path`, which must not exist, with `bytes`. Windows files carry no mode.
#[cfg(windows)]
fn write_file(path: &Path, bytes: &[u8], _mode: u32) -> Result<(), RuntimeAssemblyError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error("create", path))?;

    file.write_all(bytes).map_err(io_error("write", path))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn io_error<'a>(
    operation: &'static str,
    path: &'a Path,
) -> impl FnOnce(io::Error) -> RuntimeAssemblyError + 'a {
    move |source| RuntimeAssemblyError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}
