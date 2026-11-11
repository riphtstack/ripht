//! Assembly of a runtime generation from a finished provider run.
//!
//! [`RuntimeGenerationBuild`] names the inputs: a recipe, the directory a
//! provider run wrote, the provider license export, an explicit worker
//! executable, and a scratch directory. [`RuntimeGenerationBuild::assemble`]
//! validates the provider output, resolves the build lock, materializes and
//! probes the static PHP prefix, and writes the complete generation tree into
//! the scratch directory. [`RuntimeStore::build`](crate::RuntimeStore::build)
//! then hands that tree to [`RuntimeStore::install`](crate::RuntimeStore::install).
//!
//! Everything here happens outside the store. Assembly takes no store lock and
//! does not create the store root, so `select`, `gc`, and `list` are not held up
//! by a build that spends minutes probing a prefix; only the final copy into the
//! store runs under the publisher lock.
//!
//! # The worker
//!
//! The worker is a caller-supplied executable. Ripht produces none: a worker
//! links the same `libphp.a` as the generation it ships in, and nothing in this
//! workspace links a worker against a generation's own prefix. Assembly checks
//! that the worker is a non-empty, executable, regular file and records its
//! SHA-256 in the runtime profile. It does not check what the worker links or
//! that it starts; a consumer's own validator (for example `RuntimeBundle::load`)
//! checks the assembled tree when the store publishes it.
//!
//! # The runtime fingerprint
//!
//! The profile's runtime fingerprint is `sha256:` followed by the build-lock
//! digest. The standard worker entry point in the `ripht` facade takes its
//! runtime identity from the generation's profile; a custom worker must report
//! the same fingerprint.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::{
    ArtifactReferenceError, LicenseManifestJsonError, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeProfileError, RuntimeProfileJsonError, RuntimeProfileMetadata, RuntimeProvenance,
    RuntimeSapi,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use thiserror::Error;

use crate::{
    ProviderOutputError, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError, RuntimeRecipe,
    RuntimeRecipeError, RuntimeRecipeJsonError, RuntimeStoreError, StaticPhpCliLicenseError,
    StaticPhpCliOutputReadError, StaticPhpCliPlatformInputs, StaticPhpCliPrefixError,
    StaticPhpCliProbeExecution, StaticPhpCliProvider, ingest_static_php_cli_licenses,
    materialize_static_php_cli_prefix_with_execution, read_static_php_cli_output,
};

/// The scratch directory name prefix.
const SCRATCH_PREFIX: &str = ".ripht-build-";

/// The generation tree's file names and directories.
const RECIPE_FILE: &str = "ripht-recipe.json";
const BUILD_LOCK_FILE: &str = "ripht-build-lock.json";
const RUNTIME_FILE: &str = "ripht-runtime.json";
const LICENSES_FILE: &str = "ripht-licenses.json";
const NOTICES_DIRECTORY: &str = "notices";
const PREFIX_DIRECTORY: &str = "prefix";
const WORKER_FILE: &str = "worker";
const PHP_FILE: &str = "php";

/// The inputs of one runtime generation build.
///
/// Every path names something that already exists and stays untouched:
/// [`assemble`](Self::assemble) reads `provider_output`, `license_export`, and
/// `worker`, and writes only inside a private directory it creates under
/// `scratch`.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeGenerationBuild<'a> {
    /// The recipe the provider output was produced for.
    pub recipe: &'a RuntimeRecipe,

    /// The pinned provider that produced the output; its pin is recorded in the
    /// build lock.
    pub provider: &'a StaticPhpCliProvider,

    /// The compiler, SDK, and compiler runtime the provider run used.
    pub platform: &'a StaticPhpCliPlatformInputs,

    /// The directory the provider run wrote: `buildroot/`, `downloads/`, and
    /// `source/php-src/`.
    pub provider_output: &'a Path,

    /// The directory the provider's license export wrote.
    pub license_export: &'a Path,

    /// The worker executable the generation ships. Ripht does not produce one.
    pub worker: &'a Path,

    /// An existing directory outside the store with room for the assembled
    /// generation. The build creates one `.ripht-build-*` directory inside it and
    /// removes that directory when the assembled tree is dropped or the build
    /// fails.
    pub scratch: &'a Path,

    /// The bounds of the probe that runs the materialized `bin/php`.
    pub probe: StaticPhpCliProbeExecution,
}

/// A complete runtime generation tree that is not yet published.
///
/// The tree lives in a private scratch directory that is removed when this
/// value drops. A process killed before then leaves that directory, named
/// `.ripht-build-*`, inside the caller's scratch location; it never leaves
/// anything inside a store.
#[derive(Debug)]
pub struct RuntimeGenerationTree {
    path: PathBuf,
    build_lock_sha256: String,
    _scratch: TempDir,
}

impl RuntimeGenerationTree {
    /// The generation tree to install: `prefix/`, `php`, `worker`, `notices/`,
    /// and the four `ripht-*.json` files.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The SHA-256 of the build lock the tree was assembled from.
    pub fn build_lock_sha256(&self) -> &str {
        &self.build_lock_sha256
    }
}

/// Why a generation tree could not be assembled. Nothing was published.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeAssemblyError {
    /// The recipe is invalid.
    #[error(transparent)]
    Recipe(#[from] RuntimeRecipeError),

    /// The recipe could not be serialized.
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

    /// The prefix could not be materialized, or the staged PHP failed its probe,
    /// for example by loading an extension outside the build lock's closure.
    #[error(transparent)]
    Prefix(#[from] StaticPhpCliPrefixError),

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

    /// The worker file has no execute permission.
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

/// Why [`RuntimeStore::build`](crate::RuntimeStore::build) failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildError<E> {
    /// The generation tree could not be assembled. The store was not touched.
    #[error(transparent)]
    Assembly(#[from] RuntimeAssemblyError),

    /// The assembled tree was refused or could not be published.
    #[error(transparent)]
    Store(#[from] RuntimeStoreError<E>),
}

impl RuntimeAssemblyError {
    /// The stable snake_case code `ripht` emits as `error.code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Recipe(_) | Self::RecipeJson(_) => "recipe_invalid",
            Self::ProviderOutput(_) | Self::BuildLock(_) => "provider_output_invalid",
            Self::Prefix(_) => "prefix_invalid",
            Self::WorkerMissing { .. }
            | Self::WorkerNotRegular { .. }
            | Self::WorkerNotExecutable { .. }
            | Self::WorkerEmpty { .. } => "worker_invalid",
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

impl<E> RuntimeBuildError<E> {
    /// The stable snake_case code `ripht` emits as `error.code`: the code of the
    /// wrapped assembly or store failure.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Assembly(error) => error.code(),
            Self::Store(error) => error.code(),
        }
    }
}

impl RuntimeGenerationBuild<'_> {
    /// Assembles the generation tree in a private scratch directory.
    ///
    /// The steps are: check the worker, read and validate the provider output,
    /// bind it into a build lock, materialize and probe the prefix, copy the
    /// prefix's `bin/php` and the worker beside it, write the runtime profile,
    /// ingest the licenses, and write the recipe, build lock, profile, and license
    /// manifest. Any failure removes the scratch directory.
    pub fn assemble(&self) -> Result<RuntimeGenerationTree, RuntimeAssemblyError> {
        let worker = read_worker(self.worker)?;

        self.recipe.validate()?;

        let output = read_static_php_cli_output(self.recipe, self.provider_output)?;
        let build_lock = self.provider.build_lock(self.recipe, output)?;
        let build_lock_sha256 = build_lock.sha256()?;

        // The license bundle check refuses a path with a symbolic link in any
        // component, and a temporary directory often has one (`/var` on macOS).
        let scratch_root =
            fs::canonicalize(self.scratch).map_err(io_error("resolve", self.scratch))?;
        let scratch = tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(&scratch_root)
            .map_err(io_error("create a scratch directory in", &scratch_root))?;
        let materialized = scratch.path().join("materialized");
        let tree = scratch.path().join("generation");

        for directory in [&materialized, &tree] {
            fs::create_dir(directory).map_err(io_error("create", directory))?;
        }

        // The materializer keeps a lock file beside its destination, so the
        // prefix is built in its own directory and moved into the tree.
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

        let php_path = prefix_destination.join("bin/php");
        let php = fs::read(&php_path).map_err(io_error("read", &php_path))?;

        write_file(&tree.join(PHP_FILE), &php, 0o755)?;
        write_file(&tree.join(WORKER_FILE), &worker, 0o755)?;

        let metadata = RuntimeProfileMetadata::new(
            runtime_fingerprint(&build_lock_sha256),
            &build_lock_sha256,
            self.recipe.php_version(),
            RuntimeSapi::Embed,
            self.recipe.thread_model(),
            self.recipe.target().clone(),
            build_lock.resolved_extensions().clone(),
            RuntimeArtifacts::new(PREFIX_DIRECTORY, WORKER_FILE, PHP_FILE)?,
            RuntimeArtifactDigests::new(sha256_hex(&worker), sha256_hex(&php))?,
            RuntimeProvenance::new(build_lock.provider().provider())?
                .with_provider_version(build_lock.provider().version())?
                .with_source_digest(prefix.patched_files_sha256())?
                .with_link_plan_digest(prefix.link_plan_sha256())?,
        )?;

        build_lock.validate_runtime_profile(self.recipe, &metadata)?;

        let licenses = ingest_static_php_cli_licenses(
            &build_lock,
            &metadata,
            self.license_export,
            &tree.join(NOTICES_DIRECTORY),
        )?;

        write_file(
            &tree.join(RECIPE_FILE),
            self.recipe.to_json()?.as_bytes(),
            0o644,
        )?;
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

        Ok(RuntimeGenerationTree {
            path: tree,
            build_lock_sha256,
            _scratch: scratch,
        })
    }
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

    if metadata.permissions().mode() & 0o111 == 0 {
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

/// Creates `path`, which must not exist, with `bytes` and exactly `mode`.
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
