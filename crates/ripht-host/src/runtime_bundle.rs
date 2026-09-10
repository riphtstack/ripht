//! Loading and validating one immutable PHP runtime bundle.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{
    RuntimeError, RuntimeProfileJsonError, RuntimeProfileMetadata, RuntimeSapi, ThreadModel,
    WorkerCommand,
};
use ripht_php_sapi::validate_runtime_prefix;
use ripht_php_worker::{WORKER_ENV, WORKER_TOKEN};
use sha2::{Digest, Sha256};

const RUNTIME_METADATA_FILE: &str = "ripht-runtime.json";
const STATIC_PHP_LIBRARY: &str = "lib/libphp.a";
const PHP_CONFIG: &str = "bin/php-config";
const PHP_INCLUDE_DIRS: &[&str] = &["include/php", "php"];
/// The headers a prefix must ship, taken from the SAPI crate rather than
/// restated here.
///
/// A local copy drifts. When the SAPI shim began including
/// `Zend/zend_observer.h` the contract grew a sixth entry, and a host holding
/// its own list of five would have accepted a generation that the very crate
/// it hands that generation to refuses to build against.
use ripht_php_sapi::REQUIRED_PHP_HEADERS as REQUIRED_PREFIX_FILES;

/// The link plan a generation may stage, resolved by the SAPI crate rather than
/// named here.
///
/// The same reasoning as the headers above, and the same mistake avoided: the
/// filename used to be restated ten lines up, so a rename would have left the
/// host demanding one name while the validator it calls read another.
use ripht_php_sapi::staged_link_plan;

/// A validated, immutable PHP runtime generation.
#[derive(Clone, Debug)]
pub struct RuntimeBundle {
    root: PathBuf,
    metadata: RuntimeProfileMetadata,
    php_executable: PathBuf,
}

impl RuntimeBundle {
    /// Loads and validates a generation directory.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, RuntimeBundleError> {
        let requested_root = path.as_ref().to_path_buf();
        let root = fs::canonicalize(&requested_root).map_err(|source| RuntimeBundleError::Io {
            path: requested_root,
            source,
        })?;
        if !root.is_dir() {
            return Err(RuntimeBundleError::NotDirectory(root));
        }

        let metadata_path = root.join(RUNTIME_METADATA_FILE);
        reject_symlink_components(&root, &metadata_path, RUNTIME_METADATA_FILE)?;
        let metadata = RuntimeProfileMetadata::from_json(
            &fs::read_to_string(&metadata_path).map_err(|source| RuntimeBundleError::Io {
                path: metadata_path,
                source,
            })?,
        )
        .map_err(RuntimeBundleError::Metadata)?;

        let php_executable = root.join(metadata.artifacts().php().as_str());
        let bundle = Self {
            root,
            metadata,
            php_executable,
        };
        bundle.validate_artifacts()?;
        Ok(bundle)
    }

    /// Loads the generation selected by an immutable runtime store's `current` link.
    pub fn load_current(store: impl AsRef<Path>) -> Result<Self, RuntimeBundleError> {
        let requested_store = store.as_ref().to_path_buf();
        let store =
            fs::canonicalize(&requested_store).map_err(|source| RuntimeBundleError::Io {
                path: requested_store,
                source,
            })?;
        let current = store.join("current");
        let target = fs::read_link(&current).map_err(|source| RuntimeBundleError::Io {
            path: current.clone(),
            source,
        })?;
        if target.is_absolute() {
            return Err(RuntimeBundleError::InvalidCurrentTarget(target));
        }

        let generation = fs::canonicalize(&current).map_err(|source| RuntimeBundleError::Io {
            path: current,
            source,
        })?;
        if !generation.starts_with(&store) {
            return Err(RuntimeBundleError::CurrentEscapesStore(generation));
        }
        let relative = generation
            .strip_prefix(&store)
            .expect("generation is beneath the canonical store")
            .components()
            .collect::<Vec<_>>();
        if relative.len() != 2
            || relative[0] != std::path::Component::Normal("generations".as_ref())
        {
            return Err(RuntimeBundleError::InvalidCurrentLayout(generation));
        }

        Self::load(generation)
    }

    /// Returns the canonical generation directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the validated runtime profile.
    pub fn metadata(&self) -> &RuntimeProfileMetadata {
        &self.metadata
    }

    /// Returns the validated PHP executable path.
    pub fn php_executable(&self) -> &Path {
        &self.php_executable
    }

    /// Creates a worker command bound to this profile and application directory.
    pub fn worker_command(
        &self,
        application_root: impl Into<PathBuf>,
    ) -> Result<WorkerCommand, RuntimeBundleError> {
        // Set unconditionally. Workers spawn with a cleared environment, so
        // this is the only signal a re-executed binary gets that it was started
        // to serve rather than to run a command line — and which provider built
        // the generation says nothing about that.
        let command = WorkerCommand::from_runtime_bundle(self)
            .map(|command| command.current_dir(application_root.into()))
            .map_err(RuntimeBundleError::Runtime)?
            .env(WORKER_ENV, WORKER_TOKEN);

        Ok(command)
    }

    fn validate_artifacts(&self) -> Result<(), RuntimeBundleError> {
        if self.metadata.sapi() != RuntimeSapi::Embed {
            return Err(RuntimeBundleError::UnsupportedSapi);
        }
        if self.metadata.thread_model() != ThreadModel::Nts {
            return Err(RuntimeBundleError::UnsupportedThreadModel);
        }
        let expected_target = (std::env::consts::OS, std::env::consts::ARCH);
        let actual_target = (self.metadata.target().os(), self.metadata.target().arch());
        if actual_target != expected_target {
            return Err(RuntimeBundleError::TargetMismatch {
                expected_os: expected_target.0,
                expected_arch: expected_target.1,
                actual_os: actual_target.0.to_owned(),
                actual_arch: actual_target.1.to_owned(),
            });
        }

        let prefix = self.root.join(self.metadata.artifacts().prefix().as_str());
        let worker = self.root.join(self.metadata.artifacts().worker().as_str());
        let php_executable = &self.php_executable;
        ensure_beneath(&self.root, &prefix)?;
        ensure_beneath(&self.root, &worker)?;
        ensure_beneath(&self.root, php_executable)?;
        require_file(&self.root, &worker, "worker")?;
        if !is_executable(&worker)? {
            return Err(RuntimeBundleError::NotExecutable(worker));
        }
        require_file(&self.root, php_executable, "php")?;
        if !is_executable(php_executable)? {
            return Err(RuntimeBundleError::NotExecutable(php_executable.clone()));
        }

        validate_digest("worker", &worker, self.metadata.artifact_digests().worker())?;
        validate_digest(
            "php",
            php_executable,
            self.metadata.artifact_digests().php(),
        )?;

        let mut include_dir = None;
        for relative in PHP_INCLUDE_DIRS {
            let candidate = prefix.join(relative);
            if has_required_headers(&self.root, &candidate)? {
                include_dir = Some(candidate);
                break;
            }
        }
        let include_dir =
            include_dir.ok_or_else(|| RuntimeBundleError::IncompletePrefix(prefix.clone()))?;

        for relative in REQUIRED_PREFIX_FILES {
            require_file(&self.root, &include_dir.join(relative), relative)?;
        }
        require_file(
            &self.root,
            &prefix.join(STATIC_PHP_LIBRARY),
            STATIC_PHP_LIBRARY,
        )?;

        // A staged plan is optional only on macOS, where the SAPI crate can
        // derive it from php-config. Linux validation below requires one. Any
        // staged plan is an attestation whose recorded digest must match.
        let staged_plan = staged_link_plan(&prefix);
        match (
            staged_plan.as_deref(),
            self.metadata.provenance().link_plan_digest(),
        ) {
            (Some(link_plan_path), Some(expected_link_plan)) => {
                validate_digest("link plan", link_plan_path, expected_link_plan)?;
            }
            (Some(_), None) => {
                return Err(RuntimeBundleError::MissingLinkPlanDigest);
            }
            (None, Some(_)) => {
                return Err(RuntimeBundleError::UnexpectedLinkPlanDigest);
            }
            (None, None) => {}
        }

        // Planless macOS admission executes php-config through the shared SAPI
        // validator. Constrain that executable to this immutable generation
        // before handing it across the crate boundary. Absence still reaches
        // the shared validator so its public diagnostic remains unchanged.
        if staged_plan.is_none() && std::env::consts::OS == "macos" {
            confine_file_if_present(&self.root, &prefix.join(PHP_CONFIG), "php-config")?;
        }

        let target_env = if cfg!(target_env = "musl") {
            "musl"
        } else if cfg!(target_env = "gnu") {
            "gnu"
        } else {
            ""
        };
        validate_runtime_prefix(
            &prefix,
            std::env::consts::OS,
            std::env::consts::ARCH,
            target_env,
        )
        .map_err(|detail| RuntimeBundleError::InvalidLinkPlan {
            path: prefix.clone(),
            detail,
        })?;

        Ok(())
    }
}

fn validate_digest(
    label: &'static str,
    path: &Path,
    expected: &str,
) -> Result<(), RuntimeBundleError> {
    let actual = sha256_file(path).map_err(|source| RuntimeBundleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if actual != expected {
        return Err(RuntimeBundleError::DigestMismatch {
            label,
            path: path.to_path_buf(),
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn ensure_beneath(root: &Path, path: &Path) -> Result<(), RuntimeBundleError> {
    reject_symlink_components(root, path, "artifact")?;
    let resolved = fs::canonicalize(path).map_err(|source| RuntimeBundleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !resolved.starts_with(root) {
        return Err(RuntimeBundleError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved,
        });
    }
    Ok(())
}

fn has_required_headers(root: &Path, include_dir: &Path) -> Result<bool, RuntimeBundleError> {
    for relative in REQUIRED_PREFIX_FILES {
        let path = include_dir.join(relative);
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

fn require_file(root: &Path, path: &Path, label: &'static str) -> Result<(), RuntimeBundleError> {
    reject_symlink_components(root, path, label)?;
    let resolved = fs::canonicalize(path).map_err(|source| RuntimeBundleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !resolved.starts_with(root) {
        return Err(RuntimeBundleError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved,
        });
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(RuntimeBundleError::NotFile {
            label,
            path: path.to_path_buf(),
        }),
        Err(source) => Err(RuntimeBundleError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn confine_file_if_present(
    root: &Path,
    path: &Path,
    label: &'static str,
) -> Result<(), RuntimeBundleError> {
    reject_symlink_components(root, path, label)?;
    match fs::symlink_metadata(path) {
        Ok(_) => require_file(root, path, label),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RuntimeBundleError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn reject_symlink_components(
    root: &Path,
    path: &Path,
    label: &'static str,
) -> Result<(), RuntimeBundleError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| RuntimeBundleError::ArtifactEscapes {
            path: path.to_path_buf(),
            resolved: path.to_path_buf(),
        })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(RuntimeBundleError::SymlinkArtifact {
                    label,
                    path: current,
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(RuntimeBundleError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(())
}

fn is_executable(path: &Path) -> Result<bool, RuntimeBundleError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .map_err(|source| RuntimeBundleError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .permissions()
            .mode();
        Ok(mode & 0o111 != 0)
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(true)
    }
}

/// Failure while loading or validating a runtime generation.
#[derive(Debug)]
pub enum RuntimeBundleError {
    /// Filesystem access failed.
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Filesystem error.
        source: std::io::Error,
    },
    /// The supplied path is not a directory.
    NotDirectory(PathBuf),
    /// Runtime metadata was malformed or violated its schema.
    Metadata(RuntimeProfileJsonError),
    /// A required artifact is not a regular file.
    NotFile {
        /// Human-readable artifact label.
        label: &'static str,
        /// Path that was not a regular file.
        path: PathBuf,
    },
    /// A required runtime artifact or one of its parent directories is a symlink.
    SymlinkArtifact {
        /// Human-readable artifact label.
        label: &'static str,
        /// Symlink path.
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
    /// Named for the staged link plan because that was once the only thing
    /// checked here; it now also covers a missing archive, absent headers, and
    /// a prefix lacking its target-required link-plan source.
    InvalidLinkPlan {
        /// Link-plan path.
        path: PathBuf,
        /// Validation detail.
        detail: String,
    },
    /// The worker file is not executable on a Unix host.
    NotExecutable(PathBuf),
    /// The store's current link is absolute.
    InvalidCurrentTarget(PathBuf),
    /// The store's current link resolves outside the store.
    CurrentEscapesStore(PathBuf),
    /// The store's current link does not target exactly one generation.
    InvalidCurrentLayout(PathBuf),
    /// A bundle artifact resolves outside the generation directory.
    ArtifactEscapes {
        /// Metadata-relative path that resolved outside the bundle.
        path: PathBuf,
        /// Canonical path reached through the artifact reference.
        resolved: PathBuf,
    },
    /// The bundle targets a different operating system or architecture.
    TargetMismatch {
        /// Current host operating system.
        expected_os: &'static str,
        /// Current host architecture.
        expected_arch: &'static str,
        /// Bundle operating system.
        actual_os: String,
        /// Bundle architecture.
        actual_arch: String,
    },
    /// The bundle does not contain the embedded PHP SAPI required by Ripht.
    UnsupportedSapi,
    /// The bundle uses a PHP thread model unsupported by this host.
    UnsupportedThreadModel,
    /// The worker command could not be created.
    Runtime(RuntimeError),
}

impl fmt::Display for RuntimeBundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
            Self::NotDirectory(path) => write!(
                formatter,
                "runtime bundle is not a directory: {}",
                path.display()
            ),
            Self::Metadata(error) => write!(formatter, "invalid {RUNTIME_METADATA_FILE}: {error}"),
            Self::NotFile { label, path } => write!(
                formatter,
                "runtime {label} is not a file: {}",
                path.display()
            ),
            Self::SymlinkArtifact { label, path } => write!(
                formatter,
                "runtime {label} must not be a symlink: {}",
                path.display()
            ),
            Self::DigestMismatch {
                label,
                path,
                expected,
                actual,
            } => write!(
                formatter,
                "runtime {label} digest mismatch at {}: expected {expected}, got {actual}",
                path.display()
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
                path.display()
            ),
            Self::InvalidLinkPlan { path, detail } => write!(
                formatter,
                "runtime link plan is invalid at {}: {detail}",
                path.display()
            ),
            Self::NotExecutable(path) => write!(
                formatter,
                "runtime artifact is not executable: {}",
                path.display()
            ),
            Self::InvalidCurrentTarget(path) => write!(
                formatter,
                "runtime current target must be relative: {}",
                path.display()
            ),
            Self::CurrentEscapesStore(path) => write!(
                formatter,
                "runtime current target escapes its store: {}",
                path.display()
            ),
            Self::InvalidCurrentLayout(path) => write!(
                formatter,
                "runtime current target must be generations/<id>: {}",
                path.display()
            ),
            Self::ArtifactEscapes { path, resolved } => write!(
                formatter,
                "runtime artifact escapes its bundle: {} -> {}",
                path.display(),
                resolved.display()
            ),
            Self::TargetMismatch {
                expected_os,
                expected_arch,
                actual_os,
                actual_arch,
            } => write!(
                formatter,
                "runtime bundle targets {actual_os}/{actual_arch}, host is {expected_os}/{expected_arch}"
            ),
            Self::UnsupportedSapi => {
                formatter.write_str("runtime bundle must use the embedded PHP SAPI")
            }
            Self::UnsupportedThreadModel => {
                formatter.write_str("runtime bundle must use the non-ZTS PHP thread model")
            }
            Self::Runtime(error) => error.fmt(formatter),
        }
    }
}

impl Error for RuntimeBundleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Metadata(error) => Some(error),
            Self::Runtime(error) => Some(error),
            _ => None,
        }
    }
}
