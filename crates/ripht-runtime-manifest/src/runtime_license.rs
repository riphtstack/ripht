//! License manifest and notice-directory verification for a built PHP runtime.
//!
//! Static PHP builds link PHP together with C libraries and third-party
//! extensions, each carrying its own license notice. [`RuntimeLicenseManifest`]
//! binds a list of [`RuntimeLicenseEntry`] records and a [`ProviderPin`] to one
//! [`RuntimeProfileMetadata`] via its SHA-256 digest, and
//! [`RuntimeLicenseManifest::validate_bundle`] checks that a notices directory
//! on disk contains the exact non-empty, non-symlink files with matching
//! SHA-256 digests.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::runtime_profile::SchemaJsonObject;
use crate::{
    ArtifactReference, ArtifactReferenceError, RuntimeProfileJsonError, RuntimeProfileMetadata,
    RuntimeTargetTriple,
};

/// Current JSON schema version for [`RuntimeLicenseManifest`].
pub const RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION: u32 = 2;

/// Version-, platform-, and SHA-256-pinned identity of the build-tool
/// executable (such as `static-php-cli`) that produced a runtime.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProviderPin {
    provider: String,
    version: String,
    execution_target: RuntimeTargetTriple,
    executable_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderPinWire {
    provider: String,
    version: String,
    execution_target: RuntimeTargetTriple,
    executable_sha256: String,
}

impl<'de> Deserialize<'de> for ProviderPin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ProviderPinWire::deserialize(deserializer)?;
        Self::new(
            wire.provider,
            wire.version,
            wire.execution_target,
            wire.executable_sha256,
        )
        .map_err(de::Error::custom)
    }
}

impl ProviderPin {
    /// Creates a validated builder identity pinned to a version, target
    /// triple, and lowercase 64-character SHA-256 hex digest.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestError`] if `provider` or `version` is empty,
    /// padded, or contains NUL; if `execution_target` is invalid; or if
    /// `executable_sha256` is not a lowercase SHA-256 hex digest.
    pub fn new(
        provider: impl Into<String>,
        version: impl Into<String>,
        execution_target: RuntimeTargetTriple,
        executable_sha256: impl Into<String>,
    ) -> Result<Self, LicenseManifestError> {
        let pin = Self {
            provider: provider.into(),
            version: version.into(),
            execution_target,
            executable_sha256: executable_sha256.into(),
        };
        pin.validate()?;
        Ok(pin)
    }

    /// Returns the builder identifier (for example, `"static-php-cli"`).
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the exact builder version string.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the target triple this builder executable runs on.
    pub fn execution_target(&self) -> &RuntimeTargetTriple {
        &self.execution_target
    }

    /// Returns the lowercase SHA-256 hex digest of the builder executable.
    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256
    }

    fn validate(&self) -> Result<(), LicenseManifestError> {
        validate_identity_text("provider.provider", &self.provider)?;
        validate_identity_text("provider.version", &self.version)?;
        self.execution_target.validate().map_err(|_| {
            LicenseManifestError::InvalidTargetTriple {
                triple: self.execution_target.triple().to_string(),
            }
        })?;
        validate_sha256("provider.executable_sha256", &self.executable_sha256)
    }
}

/// Links one bundled library or extension artifact to its license identifier
/// and notice file SHA-256 digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeLicenseEntry {
    artifact: String,
    license: String,
    notice: ArtifactReference,
    notice_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeLicenseEntryWire {
    artifact: String,
    license: String,
    notice: ArtifactReference,
    notice_sha256: String,
}

impl<'de> Deserialize<'de> for RuntimeLicenseEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeLicenseEntryWire::deserialize(deserializer)?;
        Self::new(
            wire.artifact,
            wire.license,
            wire.notice.as_str(),
            wire.notice_sha256,
        )
        .map_err(de::Error::custom)
    }
}

impl RuntimeLicenseEntry {
    /// Creates a validated license entry for one artifact and its notice file.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestError`] if `artifact` has invalid characters,
    /// `license` is empty or contains NUL, `notice` is not a safe relative
    /// path, or `notice_sha256` is not a lowercase SHA-256 hex digest.
    pub fn new(
        artifact: impl Into<String>,
        license: impl Into<String>,
        notice: impl Into<String>,
        notice_sha256: impl Into<String>,
    ) -> Result<Self, LicenseManifestError> {
        let entry = Self {
            artifact: artifact.into(),
            license: license.into(),
            notice: ArtifactReference::new(notice).map_err(LicenseManifestError::InvalidNotice)?,
            notice_sha256: notice_sha256.into(),
        };
        entry.validate()?;
        Ok(entry)
    }

    /// Returns the artifact identifier (such as `"php"` or `"openssl"`).
    pub fn artifact(&self) -> &str {
        &self.artifact
    }

    /// Returns the SPDX or upstream license identifier.
    pub fn license(&self) -> &str {
        &self.license
    }

    /// Returns the bundle-relative path to the notice file.
    pub fn notice(&self) -> &ArtifactReference {
        &self.notice
    }

    /// Returns the expected lowercase SHA-256 hex digest of the notice file.
    pub fn notice_sha256(&self) -> &str {
        &self.notice_sha256
    }

    fn validate(&self) -> Result<(), LicenseManifestError> {
        validate_artifact_name(&self.artifact)?;
        validate_text("artifacts[].license", &self.license)?;
        validate_sha256("artifacts[].notice_sha256", &self.notice_sha256)
    }
}

/// Deterministic license manifest bound to one [`RuntimeProfileMetadata`].
///
/// Records the SHA-256 digest of the profile's canonical JSON, the pinned
/// builder executable ([`ProviderPin`]), and the sorted list of
/// [`RuntimeLicenseEntry`] items whose notice files ship alongside the runtime.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeLicenseManifest {
    schema_version: u32,
    runtime_profile_sha256: String,
    provider: ProviderPin,
    artifacts: Vec<RuntimeLicenseEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeLicenseManifestWire {
    schema_version: u32,
    runtime_profile_sha256: String,
    provider: ProviderPin,
    artifacts: Vec<RuntimeLicenseEntry>,
}

struct RuntimeLicenseManifestJsonWire {
    schema_version: u32,
    runtime_profile_sha256: String,
    provider: ProviderPinJsonWire,
    artifacts: Vec<RuntimeLicenseEntryJsonWire>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderPinJsonWire {
    provider: String,
    version: String,
    execution_target: RuntimeTargetTripleJsonWire,
    executable_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeTargetTripleJsonWire {
    triple: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeLicenseEntryJsonWire {
    artifact: String,
    license: String,
    notice: String,
    notice_sha256: String,
}

impl<'de> Deserialize<'de> for RuntimeLicenseManifest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeLicenseManifestWire::deserialize(deserializer)?;
        Self::from_wire(wire).map_err(de::Error::custom)
    }
}

impl RuntimeLicenseManifest {
    /// Creates a license manifest bound to `runtime_profile`, sorting
    /// `artifacts` alphabetically by artifact name.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestCreateError::RuntimeProfile`] if
    /// `runtime_profile` cannot be serialized, or
    /// [`LicenseManifestCreateError::Manifest`] if `artifacts` is empty or
    /// contains duplicate artifacts or notice paths.
    pub fn new(
        runtime_profile: &RuntimeProfileMetadata,
        provider: ProviderPin,
        mut artifacts: Vec<RuntimeLicenseEntry>,
    ) -> Result<Self, LicenseManifestCreateError> {
        let runtime_profile_sha256 = runtime_profile_sha256(runtime_profile)
            .map_err(LicenseManifestCreateError::RuntimeProfile)?;
        artifacts.sort_by(|left, right| left.artifact.cmp(&right.artifact));
        let manifest = Self {
            schema_version: RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION,
            runtime_profile_sha256,
            provider,
            artifacts,
        };
        manifest
            .validate()
            .map_err(LicenseManifestCreateError::Manifest)?;
        Ok(manifest)
    }

    /// Validates schema version, provider pin, digests, sorting, and unique
    /// artifact and notice paths.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestError`] if any check fails.
    pub fn validate(&self) -> Result<(), LicenseManifestError> {
        if self.schema_version != RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION {
            return Err(LicenseManifestError::UnsupportedSchemaVersion {
                expected: RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_sha256("runtime_profile_sha256", &self.runtime_profile_sha256)?;
        self.provider.validate()?;
        if self.artifacts.is_empty() {
            return Err(LicenseManifestError::EmptyArtifacts);
        }

        let mut previous: Option<&str> = None;
        let mut notices = BTreeSet::new();
        for entry in &self.artifacts {
            entry.validate()?;
            if let Some(previous) = previous {
                match previous.cmp(&entry.artifact) {
                    std::cmp::Ordering::Equal => {
                        return Err(LicenseManifestError::DuplicateArtifact {
                            artifact: entry.artifact.clone(),
                        });
                    }
                    std::cmp::Ordering::Greater => {
                        return Err(LicenseManifestError::ArtifactsNotSorted {
                            previous: previous.to_string(),
                            current: entry.artifact.clone(),
                        });
                    }
                    std::cmp::Ordering::Less => {}
                }
            }
            if !notices.insert(entry.notice.as_str()) {
                return Err(LicenseManifestError::DuplicateNotice {
                    notice: entry.notice.as_str().to_string(),
                });
            }
            previous = Some(entry.artifact.as_str());
        }
        Ok(())
    }

    /// Validates and serializes this manifest as deterministic pretty-printed
    /// JSON.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestJsonError::Invalid`] if validation fails, or
    /// [`LicenseManifestJsonError::Json`] if JSON serialization fails.
    pub fn to_json(&self) -> Result<String, LicenseManifestJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(LicenseManifestJsonError::Json)
    }

    /// Parses and validates a license manifest from JSON, checking
    /// `schema_version` against [`RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION`]
    /// and rejecting unknown or duplicate keys.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestJsonError::Json`] for malformed JSON or
    /// unknown keys, or [`LicenseManifestJsonError::Invalid`] when
    /// `schema_version` or any field fails validation.
    pub fn from_json(input: &str) -> Result<Self, LicenseManifestJsonError> {
        let mut envelope =
            SchemaJsonObject::from_json(input).map_err(LicenseManifestJsonError::Json)?;
        if envelope.schema_version != RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION {
            return Err(LicenseManifestJsonError::Invalid(
                LicenseManifestError::UnsupportedSchemaVersion {
                    expected: RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION,
                    found: envelope.schema_version,
                },
            ));
        }
        envelope
            .reject_unknown(&["runtime_profile_sha256", "provider", "artifacts"])
            .map_err(LicenseManifestJsonError::Json)?;
        let wire = RuntimeLicenseManifestJsonWire {
            schema_version: envelope.schema_version,
            runtime_profile_sha256: parse_required_license_json(
                envelope.take("runtime_profile_sha256"),
                "runtime_profile_sha256",
            )?,
            provider: parse_required_license_json(envelope.take("provider"), "provider")?,
            artifacts: parse_required_license_json(envelope.take("artifacts"), "artifacts")?,
        };
        Self::from_json_wire(wire).map_err(LicenseManifestJsonError::Invalid)
    }

    /// Returns the pinned builder identity.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns the lowercase SHA-256 hex digest of the bound
    /// [`RuntimeProfileMetadata`]'s canonical JSON.
    pub fn runtime_profile_sha256(&self) -> &str {
        &self.runtime_profile_sha256
    }

    /// Verifies that this manifest matches `runtime_profile` by comparing
    /// SHA-256 digests.
    ///
    /// # Errors
    ///
    /// Returns [`LicenseManifestProfileError::RuntimeProfile`] if
    /// `runtime_profile` cannot be serialized, or
    /// [`LicenseManifestProfileError::DigestMismatch`] if the digests differ.
    pub fn validate_runtime_profile(
        &self,
        runtime_profile: &RuntimeProfileMetadata,
    ) -> Result<(), LicenseManifestProfileError> {
        let found = runtime_profile_sha256(runtime_profile)
            .map_err(LicenseManifestProfileError::RuntimeProfile)?;
        if found != self.runtime_profile_sha256 {
            return Err(LicenseManifestProfileError::DigestMismatch {
                expected: self.runtime_profile_sha256.clone(),
                found,
            });
        }
        Ok(())
    }

    /// Returns the artifact license entries sorted alphabetically by artifact
    /// name.
    pub fn artifacts(&self) -> &[RuntimeLicenseEntry] {
        &self.artifacts
    }

    /// Verifies that `notices_root` matches this manifest and `runtime_profile`.
    ///
    /// Walks `notices_root` without following symlinks or Windows reparse
    /// points and checks that the directory contains the exact set of declared
    /// regular files — no missing files, no extra files, no empty files, and
    /// every SHA-256 matching its [`RuntimeLicenseEntry`].
    ///
    /// # Errors
    ///
    /// Returns [`LicenseBundleError`] on any manifest, profile-binding,
    /// directory-safety, missing/extra file, or digest-mismatch error.
    pub fn validate_bundle(
        &self,
        runtime_profile: &RuntimeProfileMetadata,
        notices_root: &Path,
    ) -> Result<(), LicenseBundleError> {
        self.validate().map_err(LicenseBundleError::Manifest)?;
        self.validate_runtime_profile(runtime_profile)
            .map_err(LicenseBundleError::RuntimeProfile)?;

        let expected: BTreeSet<PathBuf> = self
            .artifacts
            .iter()
            .map(|entry| PathBuf::from(entry.notice.as_str()))
            .collect();
        let actual = collect_notice_files(notices_root)?;
        if let Some(path) = expected.iter().find(|path| !actual.contains_key(*path)) {
            return Err(LicenseBundleError::MissingNotice { path: path.clone() });
        }
        if let Some(path) = actual.keys().find(|path| !expected.contains(*path)) {
            return Err(LicenseBundleError::ExtraNotice {
                path: (*path).clone(),
            });
        }

        for entry in &self.artifacts {
            let relative = PathBuf::from(entry.notice.as_str());
            let Some(observed) = actual.get(&relative) else {
                return Err(LicenseBundleError::MissingNotice { path: relative });
            };
            if observed.bytes == 0 {
                return Err(LicenseBundleError::EmptyNotice { path: relative });
            }
            if observed.sha256 != entry.notice_sha256 {
                return Err(LicenseBundleError::DigestMismatch {
                    path: relative,
                    expected: entry.notice_sha256.clone(),
                    found: observed.sha256.clone(),
                });
            }
        }
        Ok(())
    }

    fn from_wire(wire: RuntimeLicenseManifestWire) -> Result<Self, LicenseManifestError> {
        let manifest = Self {
            schema_version: wire.schema_version,
            runtime_profile_sha256: wire.runtime_profile_sha256,
            provider: wire.provider,
            artifacts: wire.artifacts,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn from_json_wire(wire: RuntimeLicenseManifestJsonWire) -> Result<Self, LicenseManifestError> {
        let provider = ProviderPin::new(
            wire.provider.provider,
            wire.provider.version,
            RuntimeTargetTriple::new(wire.provider.execution_target.triple).map_err(|error| {
                LicenseManifestError::InvalidTargetTriple {
                    triple: error.triple,
                }
            })?,
            wire.provider.executable_sha256,
        )?;
        let artifacts = wire
            .artifacts
            .into_iter()
            .map(|entry| {
                if entry.notice.contains('\\') {
                    return Err(LicenseManifestError::InvalidNotice(
                        ArtifactReferenceError::NonCanonical,
                    ));
                }
                RuntimeLicenseEntry::new(
                    entry.artifact,
                    entry.license,
                    entry.notice,
                    entry.notice_sha256,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_wire(RuntimeLicenseManifestWire {
            schema_version: wire.schema_version,
            runtime_profile_sha256: wire.runtime_profile_sha256,
            provider,
            artifacts,
        })
    }
}

fn required_license_field<T>(
    value: Option<T>,
    field: &'static str,
) -> Result<T, LicenseManifestJsonError> {
    value.ok_or(LicenseManifestJsonError::Invalid(
        LicenseManifestError::MissingField { field },
    ))
}

fn parse_required_license_json<T>(
    value: Option<Box<RawValue>>,
    field: &'static str,
) -> Result<T, LicenseManifestJsonError>
where
    T: for<'de> Deserialize<'de>,
{
    let value = required_license_field(value, field)?;
    serde_json::from_str(value.get()).map_err(LicenseManifestJsonError::Json)
}

#[derive(Debug)]
struct NoticeIdentity {
    bytes: u64,
    sha256: String,
}

fn collect_notice_files(
    root: &Path,
) -> Result<BTreeMap<PathBuf, NoticeIdentity>, LicenseBundleError> {
    let root_directory = open_notice_root(root)?;
    let mut files = BTreeMap::new();
    let mut pending = vec![(root_directory, PathBuf::new())];

    while let Some((directory, relative_directory)) = pending.pop() {
        let entries = directory
            .entries()
            .map_err(|source| LicenseBundleError::ReadDirectory {
                path: relative_directory.clone(),
                source,
            })?;

        for entry in entries {
            let entry = entry.map_err(|source| LicenseBundleError::ReadDirectory {
                path: relative_directory.clone(),
                source,
            })?;
            let name = entry.file_name();
            let relative = relative_directory.join(&name);
            let file_type = entry
                .file_type()
                .map_err(|source| LicenseBundleError::ReadNotice {
                    path: relative.clone(),
                    source,
                })?;

            if file_type.is_symlink() {
                return Err(LicenseBundleError::UnsafeNotice { path: relative });
            }

            if file_type.is_dir() {
                let child = directory.open_dir_nofollow(&name).map_err(|source| {
                    LicenseBundleError::ReadNotice {
                        path: relative.clone(),
                        source,
                    }
                })?;
                pending.push((child, relative));
                continue;
            }

            if !file_type.is_file() {
                return Err(LicenseBundleError::UnsafeNotice { path: relative });
            }

            let identity = read_notice(&directory, &name, &relative)?;
            files.insert(relative, identity);
        }
    }

    Ok(files)
}

fn open_notice_root(root: &Path) -> Result<Dir, LicenseBundleError> {
    if root.as_os_str().is_empty() {
        return Err(LicenseBundleError::UnsafeRoot {
            path: root.to_path_buf(),
            source: None,
        });
    }

    let start = notice_walk_start(root).ok_or_else(|| LicenseBundleError::UnsafeRoot {
        path: root.to_path_buf(),
        source: None,
    })?;
    let mut directory = Dir::open_ambient_dir(start, ambient_authority()).map_err(|source| {
        LicenseBundleError::ReadDirectory {
            path: root.to_path_buf(),
            source,
        }
    })?;

    for component in root.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            // The walk starts at the drive `notice_walk_start` admitted.
            Component::Prefix(_) if cfg!(windows) => {}
            Component::Normal(name) => {
                directory = open_notice_component(&directory, name).map_err(|source| {
                    LicenseBundleError::UnsafeRoot {
                        path: root.to_path_buf(),
                        source: Some(source),
                    }
                })?;
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(LicenseBundleError::UnsafeRoot {
                    path: root.to_path_buf(),
                    source: None,
                });
            }
        }
    }

    Ok(directory)
}

/// The directory the walk to `root` starts from: `/` for an absolute root, and
/// the current directory for a relative one.
#[cfg(not(windows))]
fn notice_walk_start(root: &Path) -> Option<PathBuf> {
    Some(PathBuf::from(if root.is_absolute() { "/" } else { "." }))
}

/// The directory the walk to `root` starts from: the drive of an absolute root,
/// written `C:\` or `\\?\C:\`, and the current directory for a relative one.
/// Any other prefix, and a root that starts at the current drive's root, has no
/// start.
#[cfg(windows)]
fn notice_walk_start(root: &Path) -> Option<PathBuf> {
    use std::path::Prefix;

    match root.components().next() {
        Some(Component::Prefix(prefix))
            if root.is_absolute()
                && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            let mut start = PathBuf::from(prefix.as_os_str());
            start.push(Component::RootDir);
            Some(start)
        }
        Some(Component::Prefix(_) | Component::RootDir) => None,
        _ => Some(PathBuf::from(".")),
    }
}

#[cfg(not(windows))]
fn open_notice_component(directory: &Dir, name: &std::ffi::OsStr) -> std::io::Result<Dir> {
    directory.open_dir_nofollow(name)
}

/// Opens the directory `name` itself, refusing a reparse point such as a
/// junction or a symbolic link.
#[cfg(windows)]
fn open_notice_component(directory: &Dir, name: &std::ffi::OsStr) -> std::io::Result<Dir> {
    use std::os::windows::fs::MetadataExt as _;

    use cap_std::fs::OpenOptionsExt as _;

    // Win32 values; the crate takes no Windows API dependency.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let mut options = OpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let file = directory.open_with(name, &options)?.into_std();
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a notice root component must be a directory and not a reparse point",
        ));
    }

    Ok(Dir::from_std_file(file))
}

fn read_notice(
    directory: &Dir,
    name: &std::ffi::OsStr,
    relative: &Path,
) -> Result<NoticeIdentity, LicenseBundleError> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let mut file =
        directory
            .open_with(name, &options)
            .map_err(|source| LicenseBundleError::ReadNotice {
                path: relative.to_path_buf(),
                source,
            })?;
    let metadata = file
        .metadata()
        .map_err(|source| LicenseBundleError::ReadNotice {
            path: relative.to_path_buf(),
            source,
        })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(LicenseBundleError::UnsafeNotice {
            path: relative.to_path_buf(),
        });
    }

    let mut bytes = 0_u64;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| LicenseBundleError::ReadNotice {
                path: relative.to_path_buf(),
                source,
            })?;
        if read == 0 {
            break;
        }
        bytes =
            bytes
                .checked_add(read as u64)
                .ok_or_else(|| LicenseBundleError::NoticeTooLarge {
                    path: relative.to_path_buf(),
                })?;
        digest.update(&buffer[..read]);
    }

    Ok(NoticeIdentity {
        bytes,
        sha256: format!("{:x}", digest.finalize()),
    })
}

fn runtime_profile_sha256(
    runtime_profile: &RuntimeProfileMetadata,
) -> Result<String, RuntimeProfileJsonError> {
    let json = runtime_profile.to_json()?;
    Ok(format!("{:x}", Sha256::digest(json.as_bytes())))
}

fn validate_text(field: &'static str, value: &str) -> Result<(), LicenseManifestError> {
    if value.trim().is_empty() {
        return Err(LicenseManifestError::EmptyField { field });
    }
    if value.contains('\0') {
        return Err(LicenseManifestError::ContainsNul { field });
    }
    Ok(())
}

fn validate_identity_text(field: &'static str, value: &str) -> Result<(), LicenseManifestError> {
    validate_text(field, value)?;
    if value.trim() != value {
        return Err(LicenseManifestError::NonCanonicalField { field });
    }
    Ok(())
}

fn validate_artifact_name(value: &str) -> Result<(), LicenseManifestError> {
    validate_text("artifacts[].artifact", value)?;
    if !value.bytes().all(|byte| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'+' | b'-' | b'.' | b'_')
    }) {
        return Err(LicenseManifestError::InvalidArtifact {
            artifact: value.to_string(),
        });
    }
    Ok(())
}

fn validate_sha256(field: &'static str, value: &str) -> Result<(), LicenseManifestError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(LicenseManifestError::InvalidDigest { field });
    }
    Ok(())
}

/// Error returned when a [`ProviderPin`], [`RuntimeLicenseEntry`], or
/// [`RuntimeLicenseManifest`] fails validation.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LicenseManifestError {
    /// A required field is missing from the JSON object.
    MissingField {
        /// Name of the missing field.
        field: &'static str,
    },
    /// A required string field is empty or whitespace-only.
    EmptyField {
        /// Name of the empty field.
        field: &'static str,
    },
    /// A string field contains a NUL byte.
    ContainsNul {
        /// Name of the field containing NUL.
        field: &'static str,
    },
    /// An identifier field has leading or trailing whitespace.
    NonCanonicalField {
        /// Name of the padded field.
        field: &'static str,
    },
    /// A SHA-256 digest field is not a 64-character lowercase hex string.
    InvalidDigest {
        /// Name of the digest field.
        field: &'static str,
    },
    /// The JSON uses a `schema_version` other than
    /// [`RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION`].
    UnsupportedSchemaVersion {
        /// Schema version expected by this crate.
        expected: u32,
        /// Schema version found in the manifest.
        found: u32,
    },
    /// The manifest lists zero artifacts.
    EmptyArtifacts,
    /// An artifact name contains characters outside lowercase ASCII letters,
    /// digits, `+`, `-`, `.`, and `_`.
    InvalidArtifact {
        /// The rejected artifact name.
        artifact: String,
    },
    /// The builder executable's target triple is invalid.
    InvalidTargetTriple {
        /// The rejected target triple.
        triple: String,
    },
    /// Two entries share the same artifact name.
    DuplicateArtifact {
        /// Duplicated artifact name.
        artifact: String,
    },
    /// Serialized artifact entries are not sorted alphabetically.
    ArtifactsNotSorted {
        /// Artifact name that appeared first.
        previous: String,
        /// Out-of-order artifact name that appeared after it.
        current: String,
    },
    /// Two entries point to the same notice file path.
    DuplicateNotice {
        /// Duplicated notice file path.
        notice: String,
    },
    /// A notice file path is unsafe or non-canonical.
    InvalidNotice(ArtifactReferenceError),
}

impl fmt::Display for LicenseManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField { field } => write!(formatter, "missing required field {field}"),
            Self::EmptyField { field } => write!(formatter, "{field} must not be empty"),
            Self::ContainsNul { field } => write!(formatter, "{field} must not contain NUL"),
            Self::NonCanonicalField { field } => {
                write!(formatter, "{field} must not contain surrounding whitespace")
            }
            Self::InvalidDigest { field } => {
                write!(formatter, "{field} must be a lowercase SHA-256 digest")
            }
            Self::UnsupportedSchemaVersion { expected, found } => write!(
                formatter,
                "unsupported runtime-license schema version {found}; expected {expected}"
            ),
            Self::EmptyArtifacts => {
                formatter.write_str("runtime-license manifest has no artifacts")
            }
            Self::InvalidArtifact { artifact } => {
                write!(formatter, "invalid runtime-license artifact {artifact:?}")
            }
            Self::InvalidTargetTriple { triple } => {
                write!(formatter, "invalid target triple {triple:?}")
            }
            Self::DuplicateArtifact { artifact } => {
                write!(formatter, "duplicate runtime-license artifact {artifact:?}")
            }
            Self::ArtifactsNotSorted { previous, current } => write!(
                formatter,
                "runtime-license artifacts are not sorted: {previous:?} precedes {current:?}"
            ),
            Self::DuplicateNotice { notice } => {
                write!(formatter, "duplicate runtime-license notice {notice:?}")
            }
            Self::InvalidNotice(error) => error.fmt(formatter),
        }
    }
}

impl Error for LicenseManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidNotice(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ArtifactReferenceError> for LicenseManifestError {
    fn from(error: ArtifactReferenceError) -> Self {
        Self::InvalidNotice(error)
    }
}

/// Error returned by [`RuntimeLicenseManifest::new`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestCreateError {
    /// The supplied [`RuntimeProfileMetadata`] failed validation or JSON
    /// serialization.
    RuntimeProfile(RuntimeProfileJsonError),
    /// The provider pin or artifact entries failed validation.
    Manifest(LicenseManifestError),
}

impl fmt::Display for LicenseManifestCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeProfile(error) => error.fmt(formatter),
            Self::Manifest(error) => error.fmt(formatter),
        }
    }
}

impl Error for LicenseManifestCreateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RuntimeProfile(error) => Some(error),
            Self::Manifest(error) => Some(error),
        }
    }
}

/// Error returned by [`RuntimeLicenseManifest::validate_runtime_profile`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestProfileError {
    /// The supplied [`RuntimeProfileMetadata`] failed validation or JSON
    /// serialization.
    RuntimeProfile(RuntimeProfileJsonError),
    /// The runtime profile's JSON digest does not match the digest recorded in
    /// the license manifest.
    DigestMismatch {
        /// Digest recorded in the license manifest.
        expected: String,
        /// Digest computed from the supplied runtime profile.
        found: String,
    },
}

impl fmt::Display for LicenseManifestProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeProfile(error) => error.fmt(formatter),
            Self::DigestMismatch { expected, found } => write!(
                formatter,
                "runtime profile has digest {found}; license manifest expects {expected}"
            ),
        }
    }
}

impl Error for LicenseManifestProfileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RuntimeProfile(error) => Some(error),
            Self::DigestMismatch { .. } => None,
        }
    }
}

/// Error returned by [`RuntimeLicenseManifest::to_json`] and
/// [`RuntimeLicenseManifest::from_json`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestJsonError {
    /// JSON syntax, type, or unknown-field error from `serde_json`.
    Json(serde_json::Error),
    /// JSON parsed, but the manifest failed validation.
    Invalid(LicenseManifestError),
}

impl fmt::Display for LicenseManifestJsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(formatter),
            Self::Invalid(error) => error.fmt(formatter),
        }
    }
}

impl Error for LicenseManifestJsonError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Invalid(error) => Some(error),
        }
    }
}

impl From<LicenseManifestError> for LicenseManifestJsonError {
    fn from(error: LicenseManifestError) -> Self {
        Self::Invalid(error)
    }
}

/// Error returned by [`RuntimeLicenseManifest::validate_bundle`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseBundleError {
    /// The manifest itself failed validation.
    Manifest(LicenseManifestError),
    /// The manifest does not match the supplied [`RuntimeProfileMetadata`].
    RuntimeProfile(LicenseManifestProfileError),
    /// The notices root directory is missing, contains `..`, traverses a
    /// symlink or reparse point, or is not a directory.
    UnsafeRoot {
        /// The rejected notices root path.
        path: PathBuf,
        /// Underlying OS error when opening a path component failed.
        source: Option<std::io::Error>,
    },
    /// A directory inside the notices tree could not be read.
    ReadDirectory {
        /// Directory path (relative to the notices root when walking inside it).
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// A notice file listed in the manifest is missing from disk.
    MissingNotice {
        /// Missing bundle-relative notice path.
        path: PathBuf,
    },
    /// A file exists in the notices directory that is not listed in the
    /// manifest.
    ExtraNotice {
        /// Unexpected bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice entry on disk is a symlink or non-regular file (such as a FIFO
    /// or device node).
    UnsafeNotice {
        /// Rejected bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice file could not be opened or read.
    ReadNotice {
        /// Bundle-relative notice path.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// A notice file exists on disk but is 0 bytes long.
    EmptyNotice {
        /// Bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice file's byte count overflowed `u64`.
    NoticeTooLarge {
        /// Bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice file's SHA-256 digest does not match its manifest entry.
    DigestMismatch {
        /// Bundle-relative notice path.
        path: PathBuf,
        /// SHA-256 hex digest declared in the manifest.
        expected: String,
        /// SHA-256 hex digest read from disk.
        found: String,
    },
}

impl fmt::Display for LicenseBundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(error) => error.fmt(formatter),
            Self::RuntimeProfile(error) => error.fmt(formatter),
            Self::UnsafeRoot { path, .. } => {
                write!(
                    formatter,
                    "license root {} is not a safe directory",
                    path.display()
                )
            }
            Self::ReadDirectory { path, source } => write!(
                formatter,
                "failed to read license directory {}: {source}",
                path.display()
            ),
            Self::MissingNotice { path } => {
                write!(formatter, "license notice {} is missing", path.display())
            }
            Self::ExtraNotice { path } => {
                write!(
                    formatter,
                    "undeclared license notice {} is present",
                    path.display()
                )
            }
            Self::UnsafeNotice { path } => write!(
                formatter,
                "license notice {} is not a regular non-symlink file",
                path.display()
            ),
            Self::ReadNotice { path, source } => {
                write!(
                    formatter,
                    "failed to read license notice {}: {source}",
                    path.display()
                )
            }
            Self::EmptyNotice { path } => {
                write!(formatter, "license notice {} is empty", path.display())
            }
            Self::NoticeTooLarge { path } => write!(
                formatter,
                "license notice {} exceeds the supported byte count",
                path.display()
            ),
            Self::DigestMismatch {
                path,
                expected,
                found,
            } => write!(
                formatter,
                "license notice {} has digest {found}; expected {expected}",
                path.display()
            ),
        }
    }
}

impl Error for LicenseBundleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Manifest(error) => Some(error),
            Self::RuntimeProfile(error) => Some(error),
            Self::UnsafeRoot { source, .. } => {
                source.as_ref().map(|error| error as &(dyn Error + 'static))
            }
            Self::ReadDirectory { source, .. } | Self::ReadNotice { source, .. } => Some(source),
            _ => None,
        }
    }
}
