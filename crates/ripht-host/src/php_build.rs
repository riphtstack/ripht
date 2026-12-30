//! Loading, verifying, and leasing immutable PHP builds (`php-build` feature).
//!
//! A PHP build is a self-contained directory containing a static PHP
//! prefix, a worker binary, manifests (`ripht-runtime.json`,
//! `ripht-recipe.json`, `ripht-build-lock.json`, `ripht-licenses.json`), and
//! SHA-256 digests. [`PhpBuild`] validates every manifest and digest before
//! letting the host build a [`WorkerCommand`] or run PHP CLI commands from it.

use std::convert::Infallible;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[cfg(windows)]
use cap_fs_ext::MetadataExt as _;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
#[cfg(unix)]
use cap_std::fs::PermissionsExt;
use cap_std::fs::{Dir, File, Metadata as CapMetadata, MetadataExt, OpenOptions};

#[cfg(unix)]
use crate::process::inheritance::ChildDescriptors;
use crate::{
    RuntimeError, RuntimeProfile, RuntimeProfileJsonError, RuntimeSapi, ThreadModel, WorkerCommand,
};
use ripht_build::{
    BuildId, BuildLease, BuildName, BuildPublicationInputsError, BuildStore, BuildStoreError,
    RuntimeBuildLock, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError, RuntimeRecipe,
    RuntimeRecipeJsonError, ensure_build_publication_inputs,
};
use ripht_php_protocol::{WORKER_ENV, WORKER_TOKEN};
use ripht_runtime_manifest::{
    LINK_PLAN_SCHEMA_VERSION, LicenseManifestJsonError, LicenseNoticesError, LinkPlanSchema,
    PHP_CONFIG, REQUIRED_PHP_HEADERS as REQUIRED_PREFIX_FILES, RuntimeLicenseManifest,
    ValidatedLinkPlan, ensure_php_prefix, inspect_link_plan_from_bytes, link_plan_schema,
    php_static_library, query_libs,
};
use sha2::{Digest, Sha256};

const RUNTIME_METADATA_FILE: &str = "ripht-runtime.json";
const RUNTIME_RECIPE_FILE: &str = "ripht-recipe.json";
const RUNTIME_BUILD_LOCK_FILE: &str = "ripht-build-lock.json";
const RUNTIME_LICENSES_FILE: &str = "ripht-licenses.json";
const RUNTIME_NOTICES_DIRECTORY: &str = "notices";
const PHP_INCLUDE_DIRS: &[&str] = &["include/php", "php"];

fn validate_runtime_target(actual: &str) -> Result<(), PhpBuildError> {
    let (expected, compatible) = match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        cfg!(target_env = "gnu"),
    ) {
        ("aarch64", "macos", _) => ("aarch64-apple-darwin", None),
        ("x86_64", "macos", _) => ("x86_64-apple-darwin", None),
        ("aarch64", "linux", true) => (
            "aarch64-unknown-linux-gnu",
            Some("aarch64-unknown-linux-musl"),
        ),
        ("x86_64", "linux", true) => (
            "x86_64-unknown-linux-gnu",
            Some("x86_64-unknown-linux-musl"),
        ),
        ("aarch64", "linux", false) => ("aarch64-unknown-linux-musl", None),
        ("x86_64", "linux", false) => ("x86_64-unknown-linux-musl", None),
        ("x86_64", "windows", _) => ("x86_64-pc-windows-msvc", None),
        (arch, os, _) => return Err(PhpBuildError::UnsupportedHost { arch, os }),
    };
    if actual == expected || compatible == Some(actual) {
        return Ok(());
    }

    Err(PhpBuildError::TargetMismatch {
        expected,
        actual: actual.to_string(),
    })
}

/// A verified, immutable PHP build directory.
///
/// Load a standalone directory with [`PhpBuild::open`], or open a managed store
/// generation with [`PhpBuild::selected`], [`PhpBuild::named`],
/// [`PhpBuild::by_id`], or [`PhpBuild::current`].
///
/// Store-backed bundles hold a shared directory lease (`flock` on Unix,
/// non-delete-sharing directory handle on Windows) that prevents garbage
/// collection (`BuildStore::clean`) from deleting the build while any clone
/// of the `PhpBuild` is alive. Keep the `PhpBuild` alive in the host process
/// for as long as workers started from it are running; worker child processes do
/// not inherit the lease.
#[derive(Clone, Debug)]
pub struct PhpBuild {
    root: PathBuf,
    metadata: RuntimeProfile,
    lease: Option<Arc<BuildLease>>,
}

/// A generation as a worker started from it sees it, from
/// [`PhpBuild::open_in_worker`].
#[derive(Clone, Debug)]
pub struct WorkerBuild {
    root: PathBuf,
    metadata: RuntimeProfile,
}

impl WorkerBuild {
    /// Returns the canonical generation directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the generation's runtime profile.
    pub fn metadata(&self) -> &RuntimeProfile {
        &self.metadata
    }
}

/// The store's validator when only the lease is taken, which never runs it.
fn no_validation(_generation: &Path) -> Result<(), Infallible> {
    Ok(())
}

type BundleStore = BuildStore<fn(&Path) -> Result<(), Infallible>>;

impl PhpBuild {
    /// Loads and validates a generation directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PhpBuildError> {
        Self::load(path.as_ref(), ArtifactCheck::Full)
    }

    /// Loads a generation for a worker its host started from it.
    ///
    /// The host ran every check of [`open`](Self::open) when it built the
    /// worker command ([`worker_command`](Self::worker_command)), including
    /// hashing the worker and php executables and every static archive the
    /// link plan names. This load checks the manifests, the link plan's digest
    /// and the prefix's layout, and that both executables are regular, singly
    /// linked, executable files, without reading an executable or an archive.
    /// It returns a [`WorkerBuild`], which starts no process.
    pub fn open_in_worker(path: impl AsRef<Path>) -> Result<WorkerBuild, PhpBuildError> {
        let Self { root, metadata, .. } = Self::load(path.as_ref(), ArtifactCheck::Layout)?;
        Ok(WorkerBuild { root, metadata })
    }

    fn load(path: &Path, artifacts: ArtifactCheck) -> Result<Self, PhpBuildError> {
        let requested_root = path.to_path_buf();
        let root = fs::canonicalize(&requested_root).map_err(|source| PhpBuildError::Io {
            path: requested_root,
            source,
        })?;
        if !root.is_dir() {
            return Err(PhpBuildError::NotDirectory(root));
        }
        let directory = open_capability_directory(&root)?;

        let metadata =
            RuntimeProfile::from_json(&read_manifest(&root, &directory, RUNTIME_METADATA_FILE)?)
                .map_err(PhpBuildError::Metadata)?;
        ensure_link_plan_schema(&root, &directory, &metadata)?;

        let build_lock = validate_generation_manifests(&root, &directory, &metadata)?;

        let bundle = Self {
            root,
            metadata,
            lease: None,
        };
        bundle.validate_artifacts(&directory, &build_lock, artifacts)?;
        Ok(bundle)
    }

    /// Refuses a generation whose link plan another Ripht staged, reading only
    /// its runtime profile and the plan's schema version.
    ///
    /// Cheaper than [`PhpBuild::open`], which runs the same check before
    /// validating anything else. A generation that stages no plan passes.
    pub fn ensure_link_plan_schema(path: impl AsRef<Path>) -> Result<(), PhpBuildError> {
        let requested_root = path.as_ref().to_path_buf();
        let root = fs::canonicalize(&requested_root).map_err(|source| PhpBuildError::Io {
            path: requested_root,
            source,
        })?;
        let directory = open_capability_directory(&root)?;
        let metadata =
            RuntimeProfile::from_json(&read_manifest(&root, &directory, RUNTIME_METADATA_FILE)?)
                .map_err(PhpBuildError::Metadata)?;
        ensure_link_plan_schema(&root, &directory, &metadata)
    }

    /// Loads the build from the store's legacy `current` link. Windows has no
    /// `current` link, and loads the default build instead.
    ///
    /// Returns an error when the link or its build is missing.
    ///
    /// The generation is leased before it is validated, so it cannot be retired
    /// between the two. `current` must be a relative link to
    /// `by-id/<64 lowercase hex characters>`, and that directory must be a
    /// frozen, read-only tree; any other shape is refused. The returned bundle
    /// and its clones keep the lease.
    pub fn current(store: impl AsRef<Path>) -> Result<Self, PhpBuildError> {
        let store = Self::open_store(store.as_ref())?;
        Self::lease_and_open(store.lease_current())
    }

    /// Loads a registered build by exact name or PHP branch and holds its generation lease.
    pub fn named(store: impl AsRef<Path>, name: &BuildName) -> Result<Self, PhpBuildError> {
        let store = Self::open_store(store.as_ref())?;
        Self::lease_and_open(store.lease_named(name))
    }

    /// Loads one exact content id and holds its generation lease.
    pub fn by_id(store: impl AsRef<Path>, build_id: &BuildId) -> Result<Self, PhpBuildError> {
        let store = Self::open_store(store.as_ref())?;
        Self::lease_and_open(store.lease_build(build_id))
    }

    /// Opens the user default set by `ripht use`, or returns `Ok(None)` before a default is set.
    pub fn selected(store: impl AsRef<Path>) -> Result<Option<Self>, PhpBuildError> {
        let store = match Self::open_store(store.as_ref()) {
            Err(PhpBuildError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            result => result?,
        };
        store
            .lease_default()
            .map_err(PhpBuildError::Lease)?
            .map(Self::open_leased)
            .transpose()
    }

    fn open_store(path: &Path) -> Result<BundleStore, PhpBuildError> {
        let store = fs::canonicalize(path).map_err(|source| PhpBuildError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        BuildStore::open(store, no_validation as fn(&Path) -> Result<(), Infallible>)
            .map_err(PhpBuildError::Lease)
    }

    fn lease_and_open(
        lease: Result<BuildLease, BuildStoreError<Infallible>>,
    ) -> Result<Self, PhpBuildError> {
        Self::open_leased(lease.map_err(PhpBuildError::Lease)?)
    }

    fn open_leased(lease: BuildLease) -> Result<Self, PhpBuildError> {
        let mut bundle = Self::open(lease.path())?;

        bundle.lease = Some(Arc::new(lease));

        Ok(bundle)
    }

    /// Returns the canonical generation directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the validated runtime profile.
    pub fn metadata(&self) -> &RuntimeProfile {
        &self.metadata
    }

    /// Creates a PHP command after revalidating this PHP build.
    ///
    /// The child inherits only its standard input, output and error.
    #[cfg(unix)]
    pub fn php_command(&self) -> Result<tokio::process::Command, PhpBuildError> {
        let current = self.revalidate()?;
        let php = current
            .root
            .join(current.metadata.artifacts().php().as_str());

        let mut command = tokio::process::Command::new(php);
        let mut descriptors = ChildDescriptors::prepare();
        // SAFETY: the callback runs after fork and before exec, and
        // `close_on_exec_above` does not allocate.
        unsafe {
            command.pre_exec(move || {
                descriptors.close_on_exec_above(libc::STDERR_FILENO);
                Ok(())
            });
        }

        Ok(command)
    }

    /// Creates a PHP command after revalidating this PHP build.
    ///
    /// A Windows generation's PHP binary is its Ripht worker, so the command
    /// runs it as `run`, which takes php's arguments.
    #[cfg(windows)]
    pub fn php_command(&self) -> Result<tokio::process::Command, PhpBuildError> {
        let current = self.revalidate()?;
        let php = current
            .root
            .join(current.metadata.artifacts().php().as_str());

        let mut command = tokio::process::Command::new(php);
        command.arg("run");

        Ok(command)
    }

    /// Creates a worker command bound to this profile and application directory.
    pub fn worker_command(
        &self,
        application_root: impl Into<PathBuf>,
    ) -> Result<WorkerCommand, PhpBuildError> {
        let current = self.revalidate()?;

        // Set unconditionally. Workers spawn with a cleared environment, so
        // this is the only signal a re-executed binary gets that it was started
        // to serve rather than to run a command line — and which provider built
        // the generation says nothing about that.
        let command = WorkerCommand::from_php_build(&current)
            .map(|command| command.current_dir(application_root.into()))
            .map_err(PhpBuildError::Runtime)?
            .env(WORKER_ENV, WORKER_TOKEN);

        Ok(command)
    }

    /// Loads the generation again and returns it with this bundle's lease.
    fn revalidate(&self) -> Result<Self, PhpBuildError> {
        let mut current = Self::open(&self.root)?;
        if current.metadata != self.metadata {
            return Err(PhpBuildError::BuildChanged(self.root.clone()));
        }

        current.lease = self.lease.clone();

        Ok(current)
    }

    fn validate_artifacts(
        &self,
        directory: &Dir,
        build_lock: &RuntimeBuildLock,
        artifacts: ArtifactCheck,
    ) -> Result<(), PhpBuildError> {
        if self.metadata.sapi() != RuntimeSapi::Embed {
            return Err(PhpBuildError::UnsupportedSapi);
        }
        if self.metadata.thread_model() != ThreadModel::Nts {
            return Err(PhpBuildError::UnsupportedThreadModel);
        }
        let target = self.metadata.target();
        validate_runtime_target(target.as_str())?;
        let target_os = target.os().expect("the supported runtime target has an OS");
        let static_library = php_static_library(target_os);

        let prefix = self.root.join(self.metadata.artifacts().prefix().as_str());
        let worker = self.root.join(self.metadata.artifacts().worker().as_str());
        let php_executable = self.root.join(self.metadata.artifacts().php().as_str());
        ensure_beneath(&self.root, &prefix)?;
        ensure_beneath(&self.root, &worker)?;
        ensure_beneath(&self.root, &php_executable)?;
        let paths = self.metadata.artifacts();
        let digests = self.metadata.artifact_digests();
        for (label, relative, path, digest) in [
            ("worker", paths.worker().as_str(), &worker, digests.worker()),
            ("php", paths.php().as_str(), &php_executable, digests.php()),
        ] {
            // A Windows generation's PHP binary is its worker, read once.
            if label == "php" && relative == paths.worker().as_str() && digest == digests.worker() {
                continue;
            }
            let executable = match artifacts {
                ArtifactCheck::Full => {
                    let file = read_verified_file(&self.root, directory, relative, label)?;
                    validate_digest_bytes(label, path, &file.bytes, digest)?;
                    file.executable
                }
                ArtifactCheck::Layout => {
                    let entry = artifact_entry(&self.root, directory, relative, label)?;
                    is_executable(&entry.name, &entry.metadata)
                }
            };
            if !executable {
                return Err(PhpBuildError::NotExecutable(path.clone()));
            }
        }

        let mut include_dir = None;
        for relative in PHP_INCLUDE_DIRS {
            let candidate = joined(&prefix, relative);
            if has_required_headers(&self.root, &candidate)? {
                include_dir = Some(candidate);
                break;
            }
        }
        let include_dir =
            include_dir.ok_or_else(|| PhpBuildError::IncompletePrefix(prefix.clone()))?;

        for relative in REQUIRED_PREFIX_FILES {
            require_file(&self.root, &joined(&include_dir, relative), relative)?;
        }
        require_file(&self.root, &joined(&prefix, static_library), static_library)?;

        // A staged plan is optional only on macOS, where the manifest crate can
        // derive it from php-config. Linux and Windows validation below require
        // one. Any staged plan is an attestation whose recorded digest must match.
        let link_plan_relative = Path::new(self.metadata.artifacts().prefix().as_str())
            .join("lib")
            .join("ripht-link-plan.json");
        let link_plan_path = self.root.join(&link_plan_relative);
        let staged_plan =
            read_optional_verified_file(&self.root, directory, &link_plan_relative, "link plan")?;
        match (
            staged_plan.as_ref(),
            self.metadata.provenance().link_plan_digest(),
        ) {
            (Some(link_plan), Some(expected_link_plan)) => {
                validate_digest_bytes(
                    "link plan",
                    &link_plan_path,
                    &link_plan.bytes,
                    expected_link_plan,
                )?;
                if matches!(artifacts, ArtifactCheck::Layout) {
                    return Ok(());
                }
                let validated = inspect_link_plan_from_bytes(
                    target_os,
                    target.arch(),
                    target.environment().unwrap_or_default(),
                    &prefix,
                    &link_plan.bytes,
                    &dunce::simplified(&link_plan_path).display().to_string(),
                )
                .map_err(|detail| PhpBuildError::InvalidLinkPlan {
                    path: link_plan_path.clone(),
                    detail,
                })?;
                validate_link_plan_source(&validated, &self.metadata, build_lock)?;
            }
            (Some(_), None) => {
                return Err(PhpBuildError::MissingLinkPlanDigest);
            }
            (None, Some(_)) => {
                return Err(PhpBuildError::UnexpectedLinkPlanDigest);
            }
            (None, None) => {}
        }
        if matches!(artifacts, ArtifactCheck::Layout) {
            return Ok(());
        }

        // Planless macOS admission runs php-config, bounded, through the shared
        // manifest validator. Constrain that executable to this immutable
        // generation first. Absence still reaches the shared validator so its
        // public diagnostic remains unchanged.
        if staged_plan.is_none() && std::env::consts::OS == "macos" {
            confine_file_if_present(&self.root, &prefix.join(PHP_CONFIG), "php-config")?;
        }

        ensure_php_prefix(
            &prefix,
            target_os,
            target.arch(),
            target.environment().unwrap_or_default(),
            query_libs,
        )
        .map_err(|detail| PhpBuildError::InvalidLinkPlan {
            path: prefix.clone(),
            detail,
        })?;

        Ok(())
    }
}

fn validate_generation_manifests(
    root: &Path,
    directory: &Dir,
    metadata: &RuntimeProfile,
) -> Result<RuntimeBuildLock, PhpBuildError> {
    let recipe = RuntimeRecipe::from_json(&read_manifest(root, directory, RUNTIME_RECIPE_FILE)?)
        .map_err(PhpBuildError::Recipe)?;
    let build_lock = RuntimeBuildLock::from_installed_json(&read_manifest(
        root,
        directory,
        RUNTIME_BUILD_LOCK_FILE,
    )?)
    .map_err(PhpBuildError::BuildLock)?;
    let licenses =
        RuntimeLicenseManifest::from_json(&read_manifest(root, directory, RUNTIME_LICENSES_FILE)?)
            .map_err(PhpBuildError::Licenses)?;

    build_lock
        .ensure_runtime_profile(&recipe, metadata)
        .map_err(PhpBuildError::BuildIdentity)?;
    ensure_build_publication_inputs(&build_lock, &licenses)
        .map_err(PhpBuildError::PublicationIdentity)?;

    let notices = root.join(RUNTIME_NOTICES_DIRECTORY);
    reject_symlink_components(root, &notices, RUNTIME_NOTICES_DIRECTORY)?;
    licenses
        .ensure_notices(metadata, &notices)
        .map_err(PhpBuildError::LicenseNotices)?;

    Ok(build_lock)
}

fn ensure_link_plan_schema(
    root: &Path,
    directory: &Dir,
    metadata: &RuntimeProfile,
) -> Result<(), PhpBuildError> {
    let relative = Path::new(metadata.artifacts().prefix().as_str())
        .join("lib")
        .join("ripht-link-plan.json");
    let Some(plan) = read_optional_verified_file(root, directory, &relative, "link plan")? else {
        return Ok(());
    };
    let Some(expected) = metadata.provenance().link_plan_digest() else {
        return Err(PhpBuildError::MissingLinkPlanDigest);
    };
    validate_digest_bytes("link plan", &root.join(&relative), &plan.bytes, expected)?;
    match link_plan_schema(&plan.bytes) {
        Ok(LinkPlanSchema::Older(found) | LinkPlanSchema::Newer(found)) => {
            Err(PhpBuildError::UnsupportedLinkPlanSchema {
                path: root.join(relative),
                php_version: metadata.php_version().to_string(),
                found,
            })
        }
        Ok(LinkPlanSchema::Current) | Err(_) => Ok(()),
    }
}

fn validate_link_plan_source(
    link_plan: &ValidatedLinkPlan,
    metadata: &RuntimeProfile,
    build_lock: &RuntimeBuildLock,
) -> Result<(), PhpBuildError> {
    let source = link_plan.source_inputs();
    validate_link_plan_source_field(
        "php_version",
        source.map(|source| source.php_version()),
        metadata.php_version(),
    )?;
    validate_link_plan_source_field(
        "build_lock_sha256",
        source.and_then(|source| source.build_lock_sha256()),
        metadata.build_lock_sha256(),
    )?;
    validate_link_plan_source_field(
        "staticphp_builder_sha256",
        source.and_then(|source| source.staticphp_builder_sha256()),
        build_lock.provider().executable_sha256(),
    )
}

fn validate_link_plan_source_field(
    field: &'static str,
    actual: Option<&str>,
    expected: &str,
) -> Result<(), PhpBuildError> {
    if actual == Some(expected) {
        return Ok(());
    }

    Err(PhpBuildError::LinkPlanSourceMismatch {
        field,
        expected: expected.to_string(),
        actual: actual.map(str::to_string),
    })
}

fn read_manifest(
    root: &Path,
    directory: &Dir,
    name: &'static str,
) -> Result<String, PhpBuildError> {
    let file = read_verified_file(root, directory, name, name)?;
    String::from_utf8(file.bytes).map_err(|error| PhpBuildError::InvalidUtf8 {
        path: root.join(name),
        error,
    })
}

fn validate_digest_bytes(
    label: &'static str,
    path: &Path,
    bytes: &[u8],
    expected: &str,
) -> Result<(), PhpBuildError> {
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual != expected {
        return Err(PhpBuildError::DigestMismatch {
            label,
            path: path.to_path_buf(),
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

struct VerifiedFile {
    bytes: Vec<u8>,
    executable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    #[cfg(unix)]
    modified_seconds: i64,
    #[cfg(unix)]
    modified_nanoseconds: i64,
    #[cfg(windows)]
    last_write: u64,
}

fn read_optional_verified_file(
    root: &Path,
    directory: &Dir,
    relative: impl AsRef<Path>,
    label: &'static str,
) -> Result<Option<VerifiedFile>, PhpBuildError> {
    match read_verified_file(root, directory, relative, label) {
        Ok(file) => Ok(Some(file)),
        Err(PhpBuildError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// How much of a generation's artifacts a load reads.
#[derive(Clone, Copy, Debug)]
enum ArtifactCheck {
    /// Hashes the worker and php executables and every static archive the link
    /// plan names, and validates the prefix against the plan.
    Full,
    /// Checks the prefix's layout and the executables' file shape, and reads no
    /// executable or archive.
    Layout,
}

/// An artifact's directory, name and metadata, reached without following a
/// symlink, once it is known to be a regular, singly linked file.
struct ArtifactEntry {
    directory: Dir,
    name: OsString,
    path: PathBuf,
    metadata: CapMetadata,
}

fn artifact_entry(
    root: &Path,
    root_directory: &Dir,
    relative: impl AsRef<Path>,
    label: &'static str,
) -> Result<ArtifactEntry, PhpBuildError> {
    let relative = relative.as_ref();
    let path = root.join(relative);
    let mut components = relative.components().peekable();
    let mut directory = root_directory
        .try_clone()
        .map_err(|source| PhpBuildError::Io {
            path: root.to_path_buf(),
            source,
        })?;
    let mut name = None;

    while let Some(component) = components.next() {
        let Component::Normal(component) = component else {
            return Err(PhpBuildError::ArtifactEscapes {
                path,
                resolved: root.join(relative),
            });
        };
        if components.peek().is_some() {
            directory =
                directory
                    .open_dir_nofollow(component)
                    .map_err(|source| PhpBuildError::Io {
                        path: root.join(relative),
                        source,
                    })?;
        } else {
            name = Some(OsString::from(component));
        }
    }

    let name = name.ok_or_else(|| PhpBuildError::ArtifactEscapes {
        path: path.clone(),
        resolved: path.clone(),
    })?;
    let before = directory
        .symlink_metadata(&name)
        .map_err(|source| PhpBuildError::Io {
            path: path.clone(),
            source,
        })?;
    if before.file_type().is_symlink() {
        return Err(PhpBuildError::SymlinkArtifact { label, path });
    }
    if !before.is_file() {
        return Err(PhpBuildError::NotFile { label, path });
    }
    if before.nlink() != 1 {
        return Err(PhpBuildError::UnsafeFileIdentity { label, path });
    }

    Ok(ArtifactEntry {
        directory,
        name,
        path,
        metadata: before,
    })
}

fn read_verified_file(
    root: &Path,
    root_directory: &Dir,
    relative: impl AsRef<Path>,
    label: &'static str,
) -> Result<VerifiedFile, PhpBuildError> {
    let ArtifactEntry {
        directory,
        name,
        path,
        metadata: before,
    } = artifact_entry(root, root_directory, relative, label)?;
    let expected = cap_snapshot(&before);
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let mut file = open_file(&directory, &name, &options).map_err(|source| PhpBuildError::Io {
        path: path.clone(),
        source,
    })?;
    let opened = file.metadata().map_err(|source| PhpBuildError::Io {
        path: path.clone(),
        source,
    })?;
    let executable = is_executable(&name, &opened);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| PhpBuildError::Io {
            path: path.clone(),
            source,
        })?;
    let current = directory
        .symlink_metadata(&name)
        .map_err(|source| PhpBuildError::Io {
            path: path.clone(),
            source,
        })?;
    let opened_after = file.metadata().map_err(|source| PhpBuildError::Io {
        path: path.clone(),
        source,
    })?;
    if opened_after.nlink() != 1
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || cap_snapshot(&opened_after) != expected
        || cap_snapshot(&current) != expected
    {
        return Err(PhpBuildError::UnsafeFileIdentity { label, path });
    }

    Ok(VerifiedFile { bytes, executable })
}

fn open_capability_directory(path: &Path) -> Result<Dir, PhpBuildError> {
    let start = walk_start(path).ok_or_else(|| PhpBuildError::ArtifactEscapes {
        path: path.to_path_buf(),
        resolved: path.to_path_buf(),
    })?;
    let mut directory =
        Dir::open_ambient_dir(start, ambient_authority()).map_err(|source| PhpBuildError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            // The walk starts at the drive `walk_start` admitted.
            Component::Prefix(_) if cfg!(windows) => {}
            Component::Normal(name) => {
                directory =
                    directory
                        .open_dir_nofollow(name)
                        .map_err(|source| PhpBuildError::Io {
                            path: path.to_path_buf(),
                            source,
                        })?;
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(PhpBuildError::ArtifactEscapes {
                    path: path.to_path_buf(),
                    resolved: path.to_path_buf(),
                });
            }
        }
    }

    Ok(directory)
}

/// The directory the walk to `path` starts from: `/` for an absolute path, and
/// the current directory for a relative one.
#[cfg(unix)]
fn walk_start(path: &Path) -> Option<&'static Path> {
    Some(Path::new(if path.is_absolute() { "/" } else { "." }))
}

/// The directory the walk to `path` starts from: the drive of an absolute path,
/// written `C:\` or `\\?\C:\`. Any other prefix, and a path without one, has
/// no start.
#[cfg(windows)]
fn walk_start(path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;

    match path.components().next() {
        Some(Component::Prefix(prefix))
            if path.is_absolute()
                && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            let mut start = PathBuf::from(prefix.as_os_str());
            start.push(Component::RootDir);
            Some(start)
        }
        _ => None,
    }
}

fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        #[cfg(unix)]
        modified_seconds: metadata.mtime(),
        #[cfg(unix)]
        modified_nanoseconds: metadata.mtime_nsec(),
        #[cfg(windows)]
        last_write: metadata.last_write_time(),
    }
}

#[cfg(unix)]
fn open_file(directory: &Dir, name: &OsStr, options: &OpenOptions) -> std::io::Result<File> {
    directory.open_with(name, options)
}

/// Opens `name`, waiting out real-time scanning, which holds a newly written
/// file exclusively for up to about 430 ms.
#[cfg(windows)]
fn open_file(directory: &Dir, name: &OsStr, options: &OpenOptions) -> std::io::Result<File> {
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match directory.open_with(name, options) {
            Err(error)
                if matches!(
                    error.raw_os_error().map(i32::cast_unsigned),
                    Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(unix)]
fn is_executable(_name: &OsStr, metadata: &CapMetadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

/// Windows runs a regular file as a program by its `.exe` name.
#[cfg(windows)]
fn is_executable(name: &OsStr, _metadata: &CapMetadata) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

fn ensure_beneath(root: &Path, path: &Path) -> Result<(), PhpBuildError> {
    reject_symlink_components(root, path, "artifact")?;
    let resolved = fs::canonicalize(path).map_err(|source| PhpBuildError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !resolved.starts_with(root) {
        return Err(PhpBuildError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved,
        });
    }
    Ok(())
}

/// `relative`, written with `/`, inside `directory`, with this platform's separators.
fn joined(directory: &Path, relative: &str) -> PathBuf {
    let mut path = directory.to_path_buf();
    path.extend(Path::new(relative));
    path
}

fn has_required_headers(root: &Path, include_dir: &Path) -> Result<bool, PhpBuildError> {
    for relative in REQUIRED_PREFIX_FILES {
        let path = joined(include_dir, relative);
        reject_symlink_components(root, &path, relative)?;
        if !fs::metadata(path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn require_file(root: &Path, path: &Path, label: &'static str) -> Result<(), PhpBuildError> {
    reject_symlink_components(root, path, label)?;
    let resolved = fs::canonicalize(path).map_err(|source| PhpBuildError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !resolved.starts_with(root) {
        return Err(PhpBuildError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved,
        });
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(PhpBuildError::NotFile {
            label,
            path: path.to_path_buf(),
        }),
        Err(source) => Err(PhpBuildError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn confine_file_if_present(
    root: &Path,
    path: &Path,
    label: &'static str,
) -> Result<(), PhpBuildError> {
    reject_symlink_components(root, path, label)?;
    match fs::symlink_metadata(path) {
        Ok(_) => require_file(root, path, label),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PhpBuildError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn reject_symlink_components(
    root: &Path,
    path: &Path,
    label: &'static str,
) -> Result<(), PhpBuildError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| PhpBuildError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved: path.to_path_buf(),
        })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(PhpBuildError::SymlinkArtifact {
                    label,
                    path: current,
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(PhpBuildError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Failure while loading or validating a PHP build.
#[derive(Debug)]
#[non_exhaustive]
pub enum PhpBuildError {
    /// Filesystem access failed.
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Filesystem error.
        source: std::io::Error,
    },
    /// A manifest contained bytes that are not valid UTF-8.
    InvalidUtf8 {
        /// Manifest path.
        path: PathBuf,
        /// UTF-8 decoding failure.
        error: std::string::FromUtf8Error,
    },
    /// The supplied path is not a directory.
    NotDirectory(PathBuf),
    /// Runtime metadata was malformed or violated its schema.
    Metadata(RuntimeProfileJsonError),
    /// The runtime construction recipe was malformed or violated its schema.
    Recipe(RuntimeRecipeJsonError),
    /// The resolved runtime build lock was malformed or violated its schema.
    BuildLock(RuntimeBuildLockJsonError),
    /// The runtime license manifest was malformed or violated its schema.
    Licenses(LicenseManifestJsonError),
    /// The recipe, build lock, and runtime profile identify different builds.
    BuildIdentity(RuntimeBuildLockProfileError),
    /// The build lock and license manifest identify different provider inputs.
    PublicationIdentity(BuildPublicationInputsError),
    /// The runtime's notice directory does not match its license manifest.
    LicenseNotices(LicenseNoticesError),
    /// A staged link plan does not identify the runtime inputs it accompanies.
    LinkPlanSourceMismatch {
        /// Link-plan source field that did not match.
        field: &'static str,
        /// Value required by the PHP build.
        expected: String,
        /// Value declared by the link plan, if any.
        actual: Option<String>,
    },
    /// The generation's link plan was staged by another Ripht, under another
    /// link plan schema.
    UnsupportedLinkPlanSchema {
        /// Link-plan path.
        path: PathBuf,
        /// The generation's PHP version.
        php_version: String,
        /// The schema it was staged under.
        found: u32,
    },
    /// A required artifact is not a regular file.
    NotFile {
        /// Human-readable artifact label.
        label: &'static str,
        /// Path that was not a regular file.
        path: PathBuf,
    },
    /// A required PHP build file or one of its parent directories is a symlink.
    SymlinkArtifact {
        /// Human-readable artifact label.
        label: &'static str,
        /// Symlink path.
        path: PathBuf,
    },
    /// A required file is a hard link or changed while its bytes were read.
    UnsafeFileIdentity {
        /// Human-readable file label.
        label: &'static str,
        /// Unsafe file path.
        path: PathBuf,
    },
    /// A staged artifact does not match its declared SHA-256 identity.
    DigestMismatch {
        /// Human-readable artifact label.
        label: &'static str,
        /// Artifact path.
        path: PathBuf,
        /// Digest declared by runtime metadata.
        expected: String,
        /// Digest computed from the staged artifact.
        actual: String,
    },
    /// Runtime metadata does not bind the bundle to its static link plan.
    MissingLinkPlanDigest,
    /// Runtime metadata claims a static link plan that is not staged.
    UnexpectedLinkPlanDigest,
    /// The static PHP prefix does not contain a complete supported header layout.
    IncompletePrefix(PathBuf),
    /// The static PHP prefix could not be validated for building against.
    ///
    /// Covers an invalid staged link plan, a missing archive, absent headers,
    /// and a prefix lacking its target-required link-plan source.
    InvalidLinkPlan {
        /// Link-plan path.
        path: PathBuf,
        /// Validation detail.
        detail: String,
    },
    /// A worker or PHP file is not executable: it has no execute permission on
    /// Unix, or no `.exe` name on Windows.
    NotExecutable(PathBuf),
    /// The build store or the requested build could not be opened.
    Lease(BuildStoreError<Infallible>),
    /// The generation's runtime profile changed after this bundle was loaded.
    BuildChanged(PathBuf),
    /// A bundle artifact resolves outside the generation directory.
    ArtifactEscapes {
        /// Metadata-relative path that resolved outside the bundle.
        path: PathBuf,
        /// Canonical path reached through the artifact reference.
        resolved: PathBuf,
    },
    /// The bundle targets a different compilation target.
    TargetMismatch {
        /// Current host compilation target.
        expected: &'static str,
        /// Bundle compilation target.
        actual: String,
    },
    /// No PHP build target exists for the host architecture and
    /// operating system; PHP builds are made for macOS and Linux on aarch64 or
    /// x86_64, and for Windows on x86_64.
    UnsupportedHost {
        /// Host architecture.
        arch: &'static str,
        /// Host operating system.
        os: &'static str,
    },
    /// The bundle does not contain the embedded PHP SAPI required by Ripht.
    UnsupportedSapi,
    /// The bundle uses a PHP thread model unsupported by this host.
    UnsupportedThreadModel,
    /// The worker command could not be created.
    Runtime(RuntimeError),
}

impl PhpBuildError {
    /// Every stable error code returned by this type.
    pub const ALL_CODES: &[&'static str] = &[
        "build_file_unavailable",
        "build_manifest_invalid",
        "build_identity_mismatch",
        "build_licenses_invalid",
        "build_link_plan_invalid",
        "build_from_older_ripht",
        "build_from_newer_ripht",
        "build_artifact_invalid",
        "build_lease_failed",
        "build_changed",
        "build_target_mismatch",
        "build_host_unsupported",
        "build_php_unsupported",
        "build_worker_failed",
    ];

    /// Returns the stable code used by Ripht diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } | Self::NotDirectory(_) => "build_file_unavailable",
            Self::InvalidUtf8 { .. }
            | Self::Metadata(_)
            | Self::Recipe(_)
            | Self::BuildLock(_)
            | Self::Licenses(_) => "build_manifest_invalid",
            Self::BuildIdentity(_) | Self::PublicationIdentity(_) | Self::DigestMismatch { .. } => {
                "build_identity_mismatch"
            }
            Self::LicenseNotices(_) => "build_licenses_invalid",
            Self::UnsupportedLinkPlanSchema { found, .. } if *found < LINK_PLAN_SCHEMA_VERSION => {
                "build_from_older_ripht"
            }
            Self::UnsupportedLinkPlanSchema { .. } => "build_from_newer_ripht",
            Self::LinkPlanSourceMismatch { .. }
            | Self::MissingLinkPlanDigest
            | Self::UnexpectedLinkPlanDigest
            | Self::IncompletePrefix(_)
            | Self::InvalidLinkPlan { .. } => "build_link_plan_invalid",
            Self::NotFile { .. }
            | Self::SymlinkArtifact { .. }
            | Self::UnsafeFileIdentity { .. }
            | Self::NotExecutable(_)
            | Self::ArtifactEscapes { .. } => "build_artifact_invalid",
            Self::Lease(_) => "build_lease_failed",
            Self::BuildChanged(_) => "build_changed",
            Self::TargetMismatch { .. } => "build_target_mismatch",
            Self::UnsupportedHost { .. } => "build_host_unsupported",
            Self::UnsupportedSapi | Self::UnsupportedThreadModel => "build_php_unsupported",
            Self::Runtime(_) => "build_worker_failed",
        }
    }
}

impl fmt::Display for PhpBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "{}: {source}", dunce::simplified(path).display())
            }
            Self::InvalidUtf8 { path, error } => {
                write!(
                    formatter,
                    "{} is not valid UTF-8: {error}",
                    dunce::simplified(path).display()
                )
            }
            Self::NotDirectory(path) => write!(
                formatter,
                "PHP build is not a directory: {}",
                dunce::simplified(path).display()
            ),
            Self::Metadata(error) => write!(formatter, "invalid {RUNTIME_METADATA_FILE}: {error}"),
            Self::Recipe(error) => write!(formatter, "invalid {RUNTIME_RECIPE_FILE}: {error}"),
            Self::BuildLock(error) => {
                write!(formatter, "invalid {RUNTIME_BUILD_LOCK_FILE}: {error}")
            }
            Self::Licenses(error) => {
                write!(formatter, "invalid {RUNTIME_LICENSES_FILE}: {error}")
            }
            Self::BuildIdentity(error) => {
                write!(formatter, "runtime construction identity mismatch: {error}")
            }
            Self::PublicationIdentity(error) => {
                write!(formatter, "runtime publication identity mismatch: {error}")
            }
            Self::LicenseNotices(error) => {
                write!(formatter, "invalid runtime license notices: {error}")
            }
            Self::LinkPlanSourceMismatch {
                field,
                expected,
                actual,
            } => write!(
                formatter,
                "link plan source {field} must be {expected:?}, found {actual:?}"
            ),
            Self::UnsupportedLinkPlanSchema {
                path,
                php_version,
                found,
            } => write!(
                formatter,
                "PHP {php_version} at {} was staged by {} Ripht (link plan schema {found}; this \
                 Ripht reads schema {LINK_PLAN_SCHEMA_VERSION})",
                dunce::simplified(path).display(),
                if *found < LINK_PLAN_SCHEMA_VERSION {
                    "an older"
                } else {
                    "a newer"
                }
            ),
            Self::NotFile { label, path } => write!(
                formatter,
                "runtime {label} is not a file: {}",
                dunce::simplified(path).display()
            ),
            Self::SymlinkArtifact { label, path } => write!(
                formatter,
                "runtime {label} must not be a symlink: {}",
                dunce::simplified(path).display()
            ),
            Self::UnsafeFileIdentity { label, path } => write!(
                formatter,
                "runtime {label} is hard linked or changed while open: {}",
                dunce::simplified(path).display()
            ),
            Self::DigestMismatch {
                label,
                path,
                expected,
                actual,
            } => write!(
                formatter,
                "runtime {label} digest mismatch at {}: expected {expected}, got {actual}",
                dunce::simplified(path).display()
            ),
            Self::MissingLinkPlanDigest => {
                write!(
                    formatter,
                    "runtime metadata is missing the link-plan digest"
                )
            }
            Self::UnexpectedLinkPlanDigest => {
                write!(
                    formatter,
                    "runtime metadata declares a link-plan digest but no link plan is staged"
                )
            }
            Self::IncompletePrefix(path) => write!(
                formatter,
                "runtime PHP prefix has no complete include/php or php header layout: {}",
                dunce::simplified(path).display()
            ),
            Self::InvalidLinkPlan { path, detail } => write!(
                formatter,
                "runtime link plan is invalid at {}: {detail}",
                dunce::simplified(path).display()
            ),
            Self::NotExecutable(path) => write!(
                formatter,
                "PHP build file is not executable: {}",
                dunce::simplified(path).display()
            ),
            Self::Lease(error) => write!(formatter, "the PHP build is not available: {error}"),
            Self::BuildChanged(path) => write!(
                formatter,
                "PHP build changed after validation: {}",
                dunce::simplified(path).display()
            ),
            Self::ArtifactEscapes { path, resolved } => write!(
                formatter,
                "PHP build file escapes its bundle: {} -> {}",
                dunce::simplified(path).display(),
                dunce::simplified(resolved).display()
            ),
            Self::TargetMismatch { expected, actual } => {
                write!(formatter, "PHP build targets {actual}, host is {expected}")
            }
            Self::UnsupportedHost { arch, os } => write!(
                formatter,
                "PHP builds support macOS and Linux on aarch64 or x86_64, and Windows on \
                 x86_64; host is {os} on {arch}"
            ),
            Self::UnsupportedSapi => {
                formatter.write_str("PHP build must use the embedded PHP SAPI")
            }
            Self::UnsupportedThreadModel => {
                formatter.write_str("PHP build must use the non-ZTS PHP thread model")
            }
            Self::Runtime(error) => error.fmt(formatter),
        }
    }
}

impl Error for PhpBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => source.source(),
            Self::Runtime(error) => error.source(),
            // Of the wrapped errors, only this one leaves its cause out of its text.
            Self::LicenseNotices(LicenseNoticesError::UnsafeRoot { source, .. }) => {
                source.as_ref().map(|error| error as &(dyn Error + 'static))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

#[cfg(test)]
mod tests {
    use super::test_support as support;
    use super::*;

    use ripht_build::{BuildCleanMode, BuildKeepReason};

    fn load_build(path: &Path) -> Result<(), PhpBuildError> {
        PhpBuild::open(path).map(|_| ())
    }

    #[test]
    fn revalidation_keeps_the_lease_of_the_bundle_it_came_from() {
        let temp = support::tempdir().unwrap();
        let store = BuildStore::open(temp.path(), load_build).unwrap();
        let leased = support::install_build(temp.path(), load_build, None, support::write_bundle);
        let bundle = PhpBuild::by_id(temp.path(), &leased).unwrap();

        let revalidated = bundle.revalidate().unwrap();

        drop(bundle);

        let report = store.clean(BuildCleanMode::default()).unwrap();

        assert!(report.removed.is_empty());
        assert!(
            report
                .kept
                .iter()
                .any(|kept| kept.build_id == leased && kept.reason == BuildKeepReason::Leased)
        );

        drop(revalidated);

        assert_eq!(
            store.clean(BuildCleanMode::default()).unwrap().removed,
            [leased]
        );
    }
}
