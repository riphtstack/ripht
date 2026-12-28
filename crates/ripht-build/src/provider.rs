//! Rendering `craft.yml` for `static-php-cli`, with a recipe's source overrides
//! staged beside it, and naming the host `static-php-cli` runs on.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::RuntimeTargetTriple;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{BuildSapi, PackageSourcePolicy, RuntimeRecipe};

/// Renders a `static-php-cli` `craft.yml` manifest for `recipe` when running
/// `static-php-cli` directly from its source checkout.
///
/// Any source override declared in `recipe` is copied from `archives` into the
/// existing `staging` directory, verified against its SHA-256 digest, and
/// referenced by its local `file://` URL in the returned YAML. Keep `staging`
/// alive until the `static-php-cli` run finishes.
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

fn source_archive_suffix(location: &str) -> Option<&'static str> {
    let path = location.split(['?', '#']).next().unwrap_or(location);
    [
        ".tar.bz2", ".tar.gz", ".tar.xz", ".tar.zst", ".tbz2", ".tgz", ".txz", ".zip",
    ]
    .into_iter()
    .find(|suffix| path.ends_with(suffix))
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

fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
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
    if configuration.file_path().is_some() || configuration.scan_directory().is_some() {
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

/// Returns the host target triple `static-php-cli` executes on for this
/// compiled binary (for example `aarch64-apple-darwin` or
/// `x86_64-unknown-linux-gnu`).
///
/// On Linux, execution follows the binary's compiled libc (`gnu` or `musl`).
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

/// Failure while naming the host `static-php-cli` runs on.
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
}

/// Failure while rendering a `craft.yml` or staging its source overrides.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderPlanError {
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
