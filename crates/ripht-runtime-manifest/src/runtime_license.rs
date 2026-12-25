//! Immutable provider and license identity for one PHP runtime.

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

/// Schema version for [`RuntimeLicenseManifest`].
pub const RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION: u32 = 2;

/// Immutable identity of the reviewed runtime-provider executable.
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
    /// Creates a version-, target-, and digest-pinned provider identity.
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

    /// Returns the provider identifier.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the exact provider version.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the exact platform on which this executable may run.
    pub fn execution_target(&self) -> &RuntimeTargetTriple {
        &self.execution_target
    }

    /// Returns the reviewed executable SHA-256 digest.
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

/// One runtime artifact and the exact notice file that licenses it.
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
    /// Creates one validated artifact-to-notice declaration.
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

    /// Returns the provider artifact identifier.
    pub fn artifact(&self) -> &str {
        &self.artifact
    }

    /// Returns the provider's license identifier.
    pub fn license(&self) -> &str {
        &self.license
    }

    /// Returns the bundle-relative notice file.
    pub fn notice(&self) -> &ArtifactReference {
        &self.notice
    }

    /// Returns the expected notice SHA-256 digest.
    pub fn notice_sha256(&self) -> &str {
        &self.notice_sha256
    }

    fn validate(&self) -> Result<(), LicenseManifestError> {
        validate_artifact_name(&self.artifact)?;
        validate_text("artifacts[].license", &self.license)?;
        validate_sha256("artifacts[].notice_sha256", &self.notice_sha256)
    }
}

/// Deterministic license summary for one immutable runtime generation.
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
    /// Creates a manifest and orders entries by artifact identifier.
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

    /// Validates schema, provider identity, ordering, and exact entry identity.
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

    /// Serializes the validated manifest as deterministic pretty JSON.
    pub fn to_json(&self) -> Result<String, LicenseManifestJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(LicenseManifestJsonError::Json)
    }

    /// Deserializes and validates one runtime-license manifest.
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

    /// Returns the reviewed provider identity.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns the SHA-256 digest of the canonical runtime-profile JSON.
    pub fn runtime_profile_sha256(&self) -> &str {
        &self.runtime_profile_sha256
    }

    /// Verifies that this manifest belongs to the supplied runtime profile.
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

    /// Returns artifact declarations in canonical order.
    pub fn artifacts(&self) -> &[RuntimeLicenseEntry] {
        &self.artifacts
    }

    /// Validates the notice directory against this manifest.
    ///
    /// The directory must contain exactly the declared regular, non-symlink
    /// files. Every file must be nonempty and match its declared digest.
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

/// Invalid provider or license-manifest data.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LicenseManifestError {
    /// A required current-schema field is missing.
    MissingField {
        /// Missing field name.
        field: &'static str,
    },
    /// A required field is empty.
    EmptyField {
        /// Field name.
        field: &'static str,
    },
    /// A required field contains a NUL byte.
    ContainsNul {
        /// Field name.
        field: &'static str,
    },
    /// An identity field contains leading or trailing whitespace.
    NonCanonicalField {
        /// Field name.
        field: &'static str,
    },
    /// A digest is not lowercase SHA-256.
    InvalidDigest {
        /// Field name.
        field: &'static str,
    },
    /// The schema version is unsupported.
    UnsupportedSchemaVersion {
        /// Supported schema version.
        expected: u32,
        /// Version found in the manifest.
        found: u32,
    },
    /// The manifest declares no artifacts.
    EmptyArtifacts,
    /// An artifact identifier is not canonical.
    InvalidArtifact {
        /// Rejected identifier.
        artifact: String,
    },
    /// A provider executable target is not an exact canonical triple.
    InvalidTargetTriple {
        /// Rejected target triple.
        triple: String,
    },
    /// Two entries declare the same artifact.
    DuplicateArtifact {
        /// Duplicated artifact identifier.
        artifact: String,
    },
    /// Serialized entries are not in canonical order.
    ArtifactsNotSorted {
        /// Earlier identifier.
        previous: String,
        /// Later identifier.
        current: String,
    },
    /// Two artifacts declare the same notice file.
    DuplicateNotice {
        /// Duplicated notice reference.
        notice: String,
    },
    /// A notice reference is unsafe.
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

/// Construction failure for a profile-bound runtime-license manifest.
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestCreateError {
    /// The canonical runtime-profile JSON could not be produced.
    RuntimeProfile(RuntimeProfileJsonError),
    /// The provider or license declarations violate the manifest contract.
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

/// Mismatch between a runtime-license manifest and runtime profile.
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestProfileError {
    /// The canonical runtime-profile JSON could not be produced.
    RuntimeProfile(RuntimeProfileJsonError),
    /// The runtime profile does not match the manifest's bound digest.
    DigestMismatch {
        /// Digest recorded by the license manifest.
        expected: String,
        /// Digest calculated from the supplied runtime profile.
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

/// Serialization or validation failure for a runtime-license manifest.
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseManifestJsonError {
    /// JSON could not be encoded or decoded.
    Json(serde_json::Error),
    /// Decoded data violates the manifest contract.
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

/// Filesystem mismatch between a license manifest and its notice directory.
#[derive(Debug)]
#[non_exhaustive]
pub enum LicenseBundleError {
    /// The manifest itself is invalid.
    Manifest(LicenseManifestError),
    /// The manifest is not bound to the supplied runtime profile.
    RuntimeProfile(LicenseManifestProfileError),
    /// The notice root is missing, a symlink, or not a directory.
    UnsafeRoot {
        /// Rejected root path.
        path: PathBuf,
        /// Filesystem failure when the root could not be opened.
        source: Option<std::io::Error>,
    },
    /// A directory could not be enumerated.
    ReadDirectory {
        /// Directory relative to the notice root when available.
        path: PathBuf,
        /// Filesystem failure.
        source: std::io::Error,
    },
    /// A declared notice is absent.
    MissingNotice {
        /// Missing bundle-relative notice path.
        path: PathBuf,
    },
    /// A stale or undeclared notice exists.
    ExtraNotice {
        /// Extra bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice is a symlink or a non-regular filesystem object.
    UnsafeNotice {
        /// Rejected bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice could not be read.
    ReadNotice {
        /// Bundle-relative notice path.
        path: PathBuf,
        /// Filesystem failure.
        source: std::io::Error,
    },
    /// A notice is empty.
    EmptyNotice {
        /// Bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice exceeds the representable byte count.
    NoticeTooLarge {
        /// Bundle-relative notice path.
        path: PathBuf,
    },
    /// A notice does not match its declared digest.
    DigestMismatch {
        /// Bundle-relative notice path.
        path: PathBuf,
        /// Declared digest.
        expected: String,
        /// Observed digest.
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
