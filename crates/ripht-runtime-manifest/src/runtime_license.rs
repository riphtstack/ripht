//! Immutable provider and license identity for one PHP runtime.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{ArtifactReference, ArtifactReferenceError, RuntimeTarget};

/// Schema version for [`RuntimeLicenseManifest`].
pub const RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Immutable identity of the reviewed runtime-provider executable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProviderPin {
    provider: String,
    version: String,
    target: RuntimeTarget,
    executable_sha256: String,
}

#[derive(Deserialize)]
struct ProviderPinWire {
    provider: String,
    version: String,
    target: RuntimeTarget,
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
            wire.target,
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
        target: RuntimeTarget,
        executable_sha256: impl Into<String>,
    ) -> Result<Self, LicenseManifestError> {
        let pin = Self {
            provider: provider.into(),
            version: version.into(),
            target,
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

    /// Returns the platform for which this executable was reviewed.
    pub fn target(&self) -> &RuntimeTarget {
        &self.target
    }

    /// Returns the reviewed executable SHA-256 digest.
    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256
    }

    fn validate(&self) -> Result<(), LicenseManifestError> {
        validate_text("provider.provider", &self.provider)?;
        validate_text("provider.version", &self.version)?;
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
    provider: ProviderPin,
    artifacts: Vec<RuntimeLicenseEntry>,
}

#[derive(Deserialize)]
struct RuntimeLicenseManifestWire {
    schema_version: u32,
    provider: ProviderPin,
    artifacts: Vec<RuntimeLicenseEntry>,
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
        provider: ProviderPin,
        mut artifacts: Vec<RuntimeLicenseEntry>,
    ) -> Result<Self, LicenseManifestError> {
        artifacts.sort_by(|left, right| left.artifact.cmp(&right.artifact));
        let manifest = Self {
            schema_version: RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION,
            provider,
            artifacts,
        };
        manifest.validate()?;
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
        let wire = serde_json::from_str(input).map_err(LicenseManifestJsonError::Json)?;
        Self::from_wire(wire).map_err(LicenseManifestJsonError::Invalid)
    }

    /// Returns the reviewed provider identity.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns artifact declarations in canonical order.
    pub fn artifacts(&self) -> &[RuntimeLicenseEntry] {
        &self.artifacts
    }

    /// Validates the notice directory against this manifest.
    ///
    /// The directory must contain exactly the declared regular, non-symlink
    /// files. Every file must be nonempty and match its declared digest.
    pub fn validate_bundle(&self, notices_root: &Path) -> Result<(), LicenseBundleError> {
        self.validate().map_err(LicenseBundleError::Manifest)?;

        let root_metadata = fs::symlink_metadata(notices_root).map_err(|source| {
            LicenseBundleError::ReadDirectory {
                path: notices_root.to_path_buf(),
                source,
            }
        })?;
        if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
            return Err(LicenseBundleError::UnsafeRoot {
                path: notices_root.to_path_buf(),
            });
        }

        let expected: BTreeSet<PathBuf> = self
            .artifacts
            .iter()
            .map(|entry| PathBuf::from(entry.notice.as_str()))
            .collect();
        let actual = collect_notice_files(notices_root)?;

        if let Some(path) = expected.difference(&actual).next() {
            return Err(LicenseBundleError::MissingNotice { path: path.clone() });
        }
        if let Some(path) = actual.difference(&expected).next() {
            return Err(LicenseBundleError::ExtraNotice { path: path.clone() });
        }

        for entry in &self.artifacts {
            let relative = PathBuf::from(entry.notice.as_str());
            let path = notices_root.join(&relative);
            let metadata =
                fs::symlink_metadata(&path).map_err(|source| LicenseBundleError::ReadNotice {
                    path: relative.clone(),
                    source,
                })?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(LicenseBundleError::UnsafeNotice { path: relative });
            }
            if metadata.len() == 0 {
                return Err(LicenseBundleError::EmptyNotice { path: relative });
            }
            let bytes = fs::read(&path).map_err(|source| LicenseBundleError::ReadNotice {
                path: relative.clone(),
                source,
            })?;
            let found = format!("{:x}", Sha256::digest(bytes));
            if found != entry.notice_sha256 {
                return Err(LicenseBundleError::DigestMismatch {
                    path: relative,
                    expected: entry.notice_sha256.clone(),
                    found,
                });
            }
        }
        Ok(())
    }

    fn from_wire(wire: RuntimeLicenseManifestWire) -> Result<Self, LicenseManifestError> {
        let manifest = Self {
            schema_version: wire.schema_version,
            provider: wire.provider,
            artifacts: wire.artifacts,
        };
        manifest.validate()?;
        Ok(manifest)
    }
}

fn collect_notice_files(root: &Path) -> Result<BTreeSet<PathBuf>, LicenseBundleError> {
    let mut files = BTreeSet::new();
    let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((directory, relative_directory)) = pending.pop() {
        let entries =
            fs::read_dir(&directory).map_err(|source| LicenseBundleError::ReadDirectory {
                path: relative_directory.clone(),
                source,
            })?;
        for entry in entries {
            let entry = entry.map_err(|source| LicenseBundleError::ReadDirectory {
                path: relative_directory.clone(),
                source,
            })?;
            let name = entry.file_name();
            let relative = relative_directory.join(name);
            let metadata = fs::symlink_metadata(entry.path()).map_err(|source| {
                LicenseBundleError::ReadNotice {
                    path: relative.clone(),
                    source,
                }
            })?;
            if metadata.file_type().is_symlink() {
                return Err(LicenseBundleError::UnsafeNotice { path: relative });
            }
            if metadata.is_dir() {
                pending.push((entry.path(), relative));
            } else if metadata.is_file() {
                files.insert(relative);
            } else {
                return Err(LicenseBundleError::UnsafeNotice { path: relative });
            }
        }
    }
    Ok(files)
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
pub enum LicenseManifestError {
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
            Self::EmptyField { field } => write!(formatter, "{field} must not be empty"),
            Self::ContainsNul { field } => write!(formatter, "{field} must not contain NUL"),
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

/// Serialization or validation failure for a runtime-license manifest.
#[derive(Debug)]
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
pub enum LicenseBundleError {
    /// The manifest itself is invalid.
    Manifest(LicenseManifestError),
    /// The notice root is missing, a symlink, or not a directory.
    UnsafeRoot {
        /// Rejected root path.
        path: PathBuf,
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
            Self::UnsafeRoot { path } => {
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
            Self::ReadDirectory { source, .. } | Self::ReadNotice { source, .. } => Some(source),
            _ => None,
        }
    }
}
