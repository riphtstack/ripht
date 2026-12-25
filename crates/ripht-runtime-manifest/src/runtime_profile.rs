//! Provider-neutral metadata for one PHP runtime profile.
//!
//! This module deliberately does not build or discover PHP. It describes the
//! result that a runtime provider can hand to a host: an immutable PHP profile,
//! its effective extensions, the worker and PHP executable artifacts that
//! implement it, and the provider provenance needed to identify that profile.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::php_extension::{
    BuiltExtension, BuiltExtensionWire, BuiltExtensions, PhpExtensionName, PhpExtensionNameError,
};

/// Schema version for [`RuntimeProfileMetadata`].
pub const RUNTIME_PROFILE_METADATA_SCHEMA_VERSION: u32 = 5;

/// The source that caused an extension to be present in a runtime profile.
///
/// Variant order is the serialized order of an extension's `sources` and is
/// part of every runtime build-lock digest, so new variants are appended.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionSource {
    /// Included by the provider's baseline profile.
    Baseline,
    /// Required by the application's Composer platform requirements.
    Composer,
    /// Requested explicitly by the host or project configuration.
    Explicit,
    /// Compiled only because another selected extension needs it. No input
    /// requested it; the provider added it to the static closure.
    Dependency,
}

impl fmt::Display for ExtensionSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Baseline => "baseline",
            Self::Composer => "composer",
            Self::Explicit => "explicit",
            Self::Dependency => "dependency",
        })
    }
}

/// Raw extension selections supplied by the three independent sources.
///
/// A closed set: the three sources are the serialized profile schema, so a new one is a schema change.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExtensionInputs {
    /// Extensions included by the selected provider baseline.
    pub baseline: Vec<String>,
    /// Extensions required by Composer platform requirements.
    pub composer_required: Vec<String>,
    /// Additional extensions requested explicitly by the project or host.
    pub explicit_additions: Vec<String>,
}

impl ExtensionInputs {
    /// Creates empty extension inputs.
    pub const fn new() -> Self {
        Self {
            baseline: Vec::new(),
            composer_required: Vec::new(),
            explicit_additions: Vec::new(),
        }
    }

    /// Resolves, normalizes, de-duplicates, and sorts all extension names.
    ///
    /// Names are case-insensitive at the input boundary. Composer's `ext-`
    /// platform-package spelling is accepted and removed from the canonical
    /// name; baseline and explicit configuration must use the bare name. The
    /// returned collection is sorted lexicographically
    /// by canonical extension name, with sources sorted by [`ExtensionSource`].
    pub fn resolve(&self) -> Result<ResolvedExtensions, ExtensionResolutionError> {
        let mut resolved = BTreeMap::<PhpExtensionName, BTreeSet<ExtensionSource>>::new();

        for (source, names) in [
            (ExtensionSource::Baseline, &self.baseline),
            (ExtensionSource::Composer, &self.composer_required),
            (ExtensionSource::Explicit, &self.explicit_additions),
        ] {
            for name in names {
                let normalized = normalize_extension_name(source, name)?;
                resolved.entry(normalized).or_default().insert(source);
            }
        }

        Ok(ResolvedExtensions(
            resolved
                .into_iter()
                .map(|(name, sources)| ResolvedExtension {
                    name,
                    sources: sources.into_iter().collect(),
                })
                .collect(),
        ))
    }
}

/// A named starting extension set a developer can pick instead of naming each
/// extension. Presets mirror static-php-cli's distribution tiers; a preset fills
/// the [`ExtensionInputs::baseline`], to which explicit additions may still be
/// added. The exact per-tier lists are Ripht's own curated mapping — verify them
/// against the pinned spc build before relying on a preset for a shipped runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtensionPreset {
    /// No extensions — a bare-core PHP build.
    None,
    /// Core essentials for scripting and simple apps.
    Basic,
    /// The common web set (Basic plus HTTP, database, image, opcache, XML).
    Common,
    /// The broad set (Common plus intl, zip, sodium, redis, and more).
    Bulk,
}

impl ExtensionPreset {
    /// The canonical extension names this preset contributes.
    #[must_use]
    pub fn extensions(self) -> Vec<&'static str> {
        const BASIC: &[&str] = &[
            "ctype",
            "filter",
            "mbstring",
            "openssl",
            "pdo",
            "pdo_sqlite",
            "sqlite3",
            "tokenizer",
        ];
        const COMMON_EXTRA: &[&str] = &[
            "bcmath",
            "curl",
            "dom",
            "fileinfo",
            "gd",
            "iconv",
            "opcache",
            "pdo_mysql",
            "phar",
            "session",
            "simplexml",
            "sockets",
            "xml",
            "zlib",
        ];
        const BULK_EXTRA: &[&str] = &[
            "bz2", "exif", "ffi", "gmp", "intl", "readline", "redis", "sodium", "zip",
        ];

        let mut names: Vec<&'static str> = match self {
            Self::None => return Vec::new(),
            Self::Basic => BASIC.to_vec(),
            Self::Common => BASIC.iter().chain(COMMON_EXTRA).copied().collect(),
            Self::Bulk => BASIC
                .iter()
                .chain(COMMON_EXTRA)
                .chain(BULK_EXTRA)
                .copied()
                .collect(),
        };
        names.sort_unstable();
        names
    }
}

impl ExtensionInputs {
    /// Starts inputs from a preset baseline. Explicit additions can be pushed
    /// onto [`ExtensionInputs::explicit_additions`] afterward.
    #[must_use]
    pub fn from_preset(preset: ExtensionPreset) -> Self {
        Self {
            baseline: preset.extensions().into_iter().map(str::to_owned).collect(),
            ..Self::new()
        }
    }
}

/// One requested extension name after source merging and canonicalization.
///
/// This is a request, not a build result: it records which inputs asked for the
/// extension. What a provider then compiled is a [`BuiltExtension`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ResolvedExtension {
    name: PhpExtensionName,
    sources: Vec<ExtensionSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolvedExtensionWire {
    name: String,
    sources: Vec<ExtensionSource>,
}

impl<'de> Deserialize<'de> for ResolvedExtension {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ResolvedExtensionWire::deserialize(deserializer)?;
        Self::from_wire(wire, 0).map_err(de::Error::custom)
    }
}

impl ResolvedExtension {
    /// Returns the canonical extension name.
    pub fn name(&self) -> &PhpExtensionName {
        &self.name
    }

    /// Returns the sorted sources that selected this extension.
    pub fn sources(&self) -> &[ExtensionSource] {
        &self.sources
    }

    fn from_wire(wire: ResolvedExtensionWire, index: usize) -> Result<Self, RuntimeProfileError> {
        let name = PhpExtensionName::new(wire.name.clone()).map_err(|error| {
            RuntimeProfileError::InvalidResolvedExtension {
                index,
                name: wire.name,
                error,
            }
        })?;

        if wire.sources.is_empty() {
            return Err(RuntimeProfileError::EmptyExtensionSources {
                name: name.as_str().to_owned(),
            });
        }

        if wire.sources.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(RuntimeProfileError::UnsortedOrDuplicateSources {
                name: name.as_str().to_owned(),
            });
        }

        if wire.sources.contains(&ExtensionSource::Dependency) {
            return Err(RuntimeProfileError::DependencyRequested {
                name: name.as_str().to_owned(),
            });
        }

        Ok(Self {
            name,
            sources: wire.sources,
        })
    }
}

/// Deterministically ordered extensions requested by a runtime recipe.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ResolvedExtensions(Vec<ResolvedExtension>);

#[derive(Deserialize)]
#[serde(transparent)]
struct ResolvedExtensionsWire(Vec<ResolvedExtension>);

impl<'de> Deserialize<'de> for ResolvedExtensions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ResolvedExtensionsWire::deserialize(deserializer)?;
        let extensions = Self(wire.0);
        extensions.validate().map_err(de::Error::custom)?;
        Ok(extensions)
    }
}

impl ResolvedExtensions {
    /// Returns the number of resolved extensions.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether no extensions were selected.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the resolved extensions in canonical order.
    pub fn as_slice(&self) -> &[ResolvedExtension] {
        &self.0
    }

    /// Returns an iterator over the resolved extensions in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = &ResolvedExtension> {
        self.0.iter()
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        validate_sorted_unique_names(self.0.iter().map(|extension| extension.name.as_str()))
    }
}

/// Refuses duplicate names and names not in ascending order.
pub(crate) fn validate_sorted_unique_names<'a>(
    names: impl Iterator<Item = &'a str>,
) -> Result<(), RuntimeProfileError> {
    let mut previous: Option<&str> = None;

    for name in names {
        if let Some(previous) = previous {
            match previous.cmp(name) {
                std::cmp::Ordering::Equal => {
                    return Err(RuntimeProfileError::DuplicateExtension {
                        name: name.to_owned(),
                    });
                }
                std::cmp::Ordering::Greater => {
                    return Err(RuntimeProfileError::ExtensionsNotSorted {
                        previous: previous.to_owned(),
                        current: name.to_owned(),
                    });
                }
                std::cmp::Ordering::Less => {}
            }
        }

        previous = Some(name);
    }

    Ok(())
}

impl<'a> IntoIterator for &'a ResolvedExtensions {
    type Item = &'a ResolvedExtension;
    type IntoIter = std::slice::Iter<'a, ResolvedExtension>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Normalizes one extension name from an input source.
fn normalize_extension_name(
    source: ExtensionSource,
    raw_name: &str,
) -> Result<PhpExtensionName, ExtensionNameError> {
    let lower = raw_name.trim().to_ascii_lowercase();
    let name = match lower.strip_prefix("ext-") {
        Some(name) if source == ExtensionSource::Composer => name,
        Some(_) => return Err(ExtensionNameError::Prefixed { source }),
        None => &lower,
    };

    PhpExtensionName::new(name).map_err(|error| match error {
        PhpExtensionNameError::Empty => ExtensionNameError::Empty { source },
        PhpExtensionNameError::Prefixed => ExtensionNameError::Prefixed { source },
        PhpExtensionNameError::InvalidCharacter { character } => {
            ExtensionNameError::InvalidCharacter { source, character }
        }
    })
}

/// Error returned when one input extension name is invalid.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExtensionNameError {
    /// The input was empty or contained only whitespace/prefix text.
    Empty {
        /// Source containing the invalid name.
        source: ExtensionSource,
    },
    /// A non-Composer input used the Composer-only `ext-` prefix.
    Prefixed {
        /// Source containing the invalid name.
        source: ExtensionSource,
    },
    /// The name contains a character outside `[a-z0-9_]` after normalization.
    InvalidCharacter {
        /// Source containing the invalid name.
        source: ExtensionSource,
        /// Invalid character.
        character: char,
    },
}

impl fmt::Display for ExtensionNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { source } => write!(formatter, "{source} extension name is empty"),
            Self::Prefixed { source } => write!(
                formatter,
                "{source} extension name must omit the `ext-` prefix"
            ),
            Self::InvalidCharacter { source, character } => write!(
                formatter,
                "{source} extension name contains invalid character {character:?}"
            ),
        }
    }
}

impl Error for ExtensionNameError {}

/// Error returned while resolving extension inputs.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExtensionResolutionError {
    /// One input name failed canonical validation.
    InvalidName(ExtensionNameError),
}

impl From<ExtensionNameError> for ExtensionResolutionError {
    fn from(error: ExtensionNameError) -> Self {
        Self::InvalidName(error)
    }
}

impl fmt::Display for ExtensionResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(error) => error.fmt(formatter),
        }
    }
}

impl Error for ExtensionResolutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidName(error) => Some(error),
        }
    }
}

/// PHP SAPI represented by a runtime profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSapi {
    /// Statically embedded PHP SAPI used by Ripht workers.
    Embed,
}

/// PHP thread model represented by a runtime profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadModel {
    /// Non-ZTS PHP, isolated to one worker process/thread.
    Nts,
}

/// Exact Rust-style target triple for a runtime or provider executable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeTargetTriple {
    triple: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeTargetTripleWire {
    triple: String,
}

impl<'de> Deserialize<'de> for RuntimeTargetTriple {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeTargetTripleWire::deserialize(deserializer)?;
        Self::new(wire.triple).map_err(de::Error::custom)
    }
}

impl RuntimeTargetTriple {
    /// Creates a target identity from one exact Rust-style triple.
    pub fn new(triple: impl Into<String>) -> Result<Self, RuntimeTargetTripleError> {
        let target = Self {
            triple: triple.into(),
        };
        target.validate()?;
        Ok(target)
    }

    /// Returns the exact target triple.
    pub fn triple(&self) -> &str {
        &self.triple
    }

    /// Returns the target architecture component.
    pub fn arch(&self) -> &str {
        self.triple.split('-').next().unwrap_or_default()
    }

    /// Returns Ripht's canonical target operating-system identifier.
    pub fn os(&self) -> Option<&'static str> {
        let components = self.triple.split('-');
        if components.clone().any(|component| component == "darwin") {
            Some("macos")
        } else if components.clone().any(|component| component == "linux") {
            Some("linux")
        } else if components.clone().any(|component| component == "windows") {
            Some("windows")
        } else {
            None
        }
    }

    /// Returns the target environment component when one is explicit.
    pub fn environment(&self) -> Option<&str> {
        self.triple
            .split('-')
            .next_back()
            .filter(|component| matches!(*component, "gnu" | "musl" | "msvc"))
    }

    pub(crate) fn validate(&self) -> Result<(), RuntimeTargetTripleError> {
        let mut components = self.triple.split('-');
        if self.triple.trim() != self.triple
            || self.triple.contains('\0')
            || components.clone().count() < 3
            || components.any(str::is_empty)
            || !self.triple.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'-' | b'_' | b'.')
            })
        {
            return Err(RuntimeTargetTripleError {
                triple: self.triple.clone(),
            });
        }
        Ok(())
    }
}

/// Invalid or noncanonical Rust-style target triple.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeTargetTripleError {
    /// Rejected target triple.
    pub triple: String,
}

impl fmt::Display for RuntimeTargetTripleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid target triple {:?}", self.triple)
    }
}

impl Error for RuntimeTargetTripleError {}

/// A safe relative reference to an artifact within a runtime bundle.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ArtifactReference(String);

impl ArtifactReference {
    /// Creates an artifact reference, rejecting absolute and traversal paths.
    pub fn new(reference: impl Into<String>) -> Result<Self, ArtifactReferenceError> {
        let reference = reference.into().replace('\\', "/");
        validate_artifact_reference(&reference)?;
        Ok(Self(reference))
    }

    /// Returns the normalized bundle-relative reference.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ArtifactReference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let reference = String::deserialize(deserializer)?;
        validate_artifact_reference(&reference).map_err(de::Error::custom)?;
        Ok(Self(reference))
    }
}

fn validate_artifact_reference(reference: &str) -> Result<(), ArtifactReferenceError> {
    if reference.is_empty() {
        return Err(ArtifactReferenceError::Empty);
    }

    if reference.contains('\0') {
        return Err(ArtifactReferenceError::ContainsNul);
    }

    if reference.contains('\\') {
        return Err(ArtifactReferenceError::NonCanonical);
    }

    if reference.starts_with('/') || is_windows_drive_path(reference) {
        return Err(ArtifactReferenceError::Absolute);
    }

    for component in reference.split('/') {
        if component == ".." {
            return Err(ArtifactReferenceError::Traversal);
        }
        if component.is_empty() || component == "." {
            return Err(ArtifactReferenceError::NonCanonical);
        }
    }

    Ok(())
}

fn is_windows_drive_path(reference: &str) -> bool {
    let bytes = reference.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Error returned for an unsafe runtime-bundle artifact reference.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ArtifactReferenceError {
    /// The reference is empty.
    Empty,
    /// The reference contains a NUL byte.
    ContainsNul,
    /// The reference is absolute or drive-qualified on Unix, Windows, or UNC path syntax.
    Absolute,
    /// The reference attempts to escape the runtime bundle.
    Traversal,
    /// The reference contains an empty or current-directory component.
    NonCanonical,
}

impl fmt::Display for ArtifactReferenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "artifact reference is empty",
            Self::ContainsNul => "artifact reference contains a NUL byte",
            Self::Absolute => "artifact reference must not be absolute",
            Self::Traversal => "artifact reference must not contain parent traversal",
            Self::NonCanonical => {
                "artifact reference must not contain empty or current-directory components"
            }
        })
    }
}

impl Error for ArtifactReferenceError {}

/// Runtime artifacts addressed relative to one runtime bundle.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeArtifacts {
    prefix: ArtifactReference,
    worker: ArtifactReference,
    php: ArtifactReference,
}

/// SHA-256 identities for the executable artifacts in one runtime bundle.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeArtifactDigests {
    worker: String,
    php: String,
}

impl RuntimeArtifactDigests {
    /// Creates validated executable digests.
    pub fn new(
        worker: impl Into<String>,
        php: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let digests = Self {
            worker: worker.into(),
            php: php.into(),
        };
        digests.validate()?;
        Ok(digests)
    }

    /// Returns the worker executable digest.
    pub fn worker(&self) -> &str {
        &self.worker
    }

    /// Returns the PHP CLI executable digest.
    pub fn php(&self) -> &str {
        &self.php
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        validate_sha256("artifact_digests.worker", &self.worker)?;
        validate_sha256("artifact_digests.php", &self.php)?;
        Ok(())
    }
}

impl RuntimeArtifacts {
    /// Creates validated references for the PHP prefix, worker, and PHP executable.
    pub fn new(
        prefix: impl Into<String>,
        worker: impl Into<String>,
        php: impl Into<String>,
    ) -> Result<Self, ArtifactReferenceError> {
        Ok(Self {
            prefix: ArtifactReference::new(prefix)?,
            worker: ArtifactReference::new(worker)?,
            php: ArtifactReference::new(php)?,
        })
    }

    /// Returns the bundle-relative PHP prefix reference.
    pub fn prefix(&self) -> &ArtifactReference {
        &self.prefix
    }

    /// Returns the bundle-relative worker executable reference.
    pub fn worker(&self) -> &ArtifactReference {
        &self.worker
    }

    /// Returns the bundle-relative PHP executable reference.
    pub fn php(&self) -> &ArtifactReference {
        &self.php
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        validate_artifact_reference(self.prefix.as_str())
            .map_err(RuntimeProfileError::InvalidArtifactReference)?;
        validate_artifact_reference(self.worker.as_str())
            .map_err(RuntimeProfileError::InvalidArtifactReference)?;
        validate_artifact_reference(self.php.as_str())
            .map_err(RuntimeProfileError::InvalidArtifactReference)?;
        Ok(())
    }
}

/// Provider and source identity for a runtime profile.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeProvenance {
    provider: String,
    provider_version: Option<String>,
    source_digest: Option<String>,
    link_plan_digest: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeProvenanceWire {
    provider: String,
    provider_version: Option<String>,
    source_digest: Option<String>,
    link_plan_digest: Option<String>,
}

impl<'de> Deserialize<'de> for RuntimeProvenance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeProvenanceWire::deserialize(deserializer)?;
        let provenance = Self {
            provider: wire.provider,
            provider_version: wire.provider_version,
            source_digest: wire.source_digest,
            link_plan_digest: wire.link_plan_digest,
        };
        provenance.validate().map_err(de::Error::custom)?;
        Ok(provenance)
    }
}

impl RuntimeProvenance {
    /// Creates provider provenance without embedding machine-specific paths.
    pub fn new(provider: impl Into<String>) -> Result<Self, RuntimeProfileError> {
        let provider = provider.into();
        validate_nonempty("provenance.provider", &provider)?;
        Ok(Self {
            provider,
            provider_version: None,
            source_digest: None,
            link_plan_digest: None,
        })
    }

    /// Sets the provider version.
    pub fn with_provider_version(
        mut self,
        version: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let version = version.into();
        validate_nonempty("provenance.provider_version", &version)?;
        self.provider_version = Some(version);
        Ok(self)
    }

    /// Sets the source digest.
    pub fn with_source_digest(
        mut self,
        digest: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let digest = digest.into();
        validate_nonempty("provenance.source_digest", &digest)?;
        self.source_digest = Some(digest);
        Ok(self)
    }

    /// Sets the linker-plan digest.
    pub fn with_link_plan_digest(
        mut self,
        digest: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let digest = digest.into();
        validate_nonempty("provenance.link_plan_digest", &digest)?;
        self.link_plan_digest = Some(digest);
        Ok(self)
    }

    /// Returns the provider identifier.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the optional provider version.
    pub fn provider_version(&self) -> Option<&str> {
        self.provider_version.as_deref()
    }

    /// Returns the optional source digest.
    pub fn source_digest(&self) -> Option<&str> {
        self.source_digest.as_deref()
    }

    /// Returns the optional linker-plan digest.
    pub fn link_plan_digest(&self) -> Option<&str> {
        self.link_plan_digest.as_deref()
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        validate_nonempty("provenance.provider", &self.provider)?;
        if let Some(version) = &self.provider_version {
            validate_nonempty("provenance.provider_version", version)?;
        }
        if let Some(digest) = &self.source_digest {
            validate_nonempty("provenance.source_digest", digest)?;
        }
        if let Some(digest) = &self.link_plan_digest {
            validate_nonempty("provenance.link_plan_digest", digest)?;
        }
        Ok(())
    }
}

/// Provider-neutral metadata for one immutable PHP runtime profile.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeProfileMetadata {
    schema_version: u32,
    runtime_fingerprint: String,
    build_lock_sha256: String,
    php_version: String,
    sapi: RuntimeSapi,
    thread_model: ThreadModel,
    target: RuntimeTargetTriple,
    extensions: BuiltExtensions,
    artifacts: RuntimeArtifacts,
    artifact_digests: RuntimeArtifactDigests,
    provenance: RuntimeProvenance,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeProfileMetadataWire {
    schema_version: u32,
    runtime_fingerprint: String,
    build_lock_sha256: String,
    php_version: String,
    sapi: RuntimeSapi,
    thread_model: ThreadModel,
    target: RuntimeTargetTriple,
    extensions: BuiltExtensions,
    artifacts: RuntimeArtifacts,
    artifact_digests: RuntimeArtifactDigests,
    provenance: RuntimeProvenance,
}

impl<'de> Deserialize<'de> for RuntimeProfileMetadata {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeProfileMetadataWire::deserialize(deserializer)?;
        Self::from_wire(wire).map_err(de::Error::custom)
    }
}

impl RuntimeProfileMetadata {
    /// Creates validated metadata for one runtime profile.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runtime_fingerprint: impl Into<String>,
        build_lock_sha256: impl Into<String>,
        php_version: impl Into<String>,
        sapi: RuntimeSapi,
        thread_model: ThreadModel,
        target: RuntimeTargetTriple,
        extensions: BuiltExtensions,
        artifacts: RuntimeArtifacts,
        artifact_digests: RuntimeArtifactDigests,
        provenance: RuntimeProvenance,
    ) -> Result<Self, RuntimeProfileError> {
        let metadata = Self {
            schema_version: RUNTIME_PROFILE_METADATA_SCHEMA_VERSION,
            runtime_fingerprint: runtime_fingerprint.into(),
            build_lock_sha256: build_lock_sha256.into(),
            php_version: php_version.into(),
            sapi,
            thread_model,
            target,
            extensions,
            artifacts,
            artifact_digests,
            provenance,
        };
        metadata.validate()?;
        Ok(metadata)
    }

    /// Validates metadata obtained from a trusted or deserialized source.
    pub fn validate(&self) -> Result<(), RuntimeProfileError> {
        if self.schema_version != RUNTIME_PROFILE_METADATA_SCHEMA_VERSION {
            return Err(RuntimeProfileError::UnsupportedSchemaVersion {
                expected: RUNTIME_PROFILE_METADATA_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }

        validate_nonempty("runtime_fingerprint", &self.runtime_fingerprint)?;
        validate_sha256("build_lock_sha256", &self.build_lock_sha256)?;
        validate_nonempty("php_version", &self.php_version)?;
        self.target.validate()?;
        self.extensions.validate()?;
        self.provenance.validate()?;
        self.artifacts.validate()?;
        self.artifact_digests.validate()?;

        Ok(())
    }

    /// Serializes validated metadata as deterministic pretty JSON.
    pub fn to_json(&self) -> Result<String, RuntimeProfileJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(RuntimeProfileJsonError::Json)
    }

    /// Deserializes and validates runtime metadata JSON.
    pub fn from_json(input: &str) -> Result<Self, RuntimeProfileJsonError> {
        let mut envelope =
            SchemaJsonObject::from_json(input).map_err(RuntimeProfileJsonError::Json)?;
        if envelope.schema_version != RUNTIME_PROFILE_METADATA_SCHEMA_VERSION {
            return Err(RuntimeProfileJsonError::Invalid(
                RuntimeProfileError::UnsupportedSchemaVersion {
                    expected: RUNTIME_PROFILE_METADATA_SCHEMA_VERSION,
                    found: envelope.schema_version,
                },
            ));
        }
        envelope
            .reject_unknown(&[
                "runtime_fingerprint",
                "build_lock_sha256",
                "php_version",
                "sapi",
                "thread_model",
                "target",
                "extensions",
                "artifacts",
                "artifact_digests",
                "provenance",
            ])
            .map_err(RuntimeProfileJsonError::Json)?;
        let extensions: Vec<BuiltExtensionWire> =
            parse_required_profile_json(envelope.take("extensions"), "extensions")?;
        let extensions = BuiltExtensions::from_ordered(
            extensions
                .into_iter()
                .enumerate()
                .map(|(index, extension)| BuiltExtension::from_wire(extension, index))
                .collect::<Result<_, _>>()?,
        )?;
        let wire = RuntimeProfileMetadataWire {
            schema_version: envelope.schema_version,
            runtime_fingerprint: parse_required_profile_json(
                envelope.take("runtime_fingerprint"),
                "runtime_fingerprint",
            )?,
            build_lock_sha256: parse_required_profile_json(
                envelope.take("build_lock_sha256"),
                "build_lock_sha256",
            )?,
            php_version: parse_required_profile_json(envelope.take("php_version"), "php_version")?,
            sapi: parse_required_profile_json(envelope.take("sapi"), "sapi")?,
            thread_model: parse_required_profile_json(
                envelope.take("thread_model"),
                "thread_model",
            )?,
            target: parse_required_profile_json(envelope.take("target"), "target")?,
            extensions,
            artifacts: parse_required_profile_json(envelope.take("artifacts"), "artifacts")?,
            artifact_digests: parse_required_profile_json(
                envelope.take("artifact_digests"),
                "artifact_digests",
            )?,
            provenance: parse_required_profile_json(envelope.take("provenance"), "provenance")?,
        };
        Self::from_wire(wire).map_err(RuntimeProfileJsonError::Invalid)
    }

    /// Returns the runtime fingerprint.
    pub fn runtime_fingerprint(&self) -> &str {
        &self.runtime_fingerprint
    }

    /// Returns the canonical runtime-build-lock digest.
    pub fn build_lock_sha256(&self) -> &str {
        &self.build_lock_sha256
    }

    /// Returns the PHP version identity.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the SAPI identity.
    pub fn sapi(&self) -> RuntimeSapi {
        self.sapi
    }

    /// Returns the PHP thread-model identity.
    pub fn thread_model(&self) -> ThreadModel {
        self.thread_model
    }

    /// Returns the target identity.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns the static extension closure the runtime was built with.
    pub fn extensions(&self) -> &BuiltExtensions {
        &self.extensions
    }

    /// Returns the bundle-relative artifact references.
    pub fn artifacts(&self) -> &RuntimeArtifacts {
        &self.artifacts
    }

    /// Returns SHA-256 identities for the executable artifacts.
    pub fn artifact_digests(&self) -> &RuntimeArtifactDigests {
        &self.artifact_digests
    }

    /// Returns provider and source provenance.
    pub fn provenance(&self) -> &RuntimeProvenance {
        &self.provenance
    }

    fn from_wire(wire: RuntimeProfileMetadataWire) -> Result<Self, RuntimeProfileError> {
        let metadata = Self {
            schema_version: wire.schema_version,
            runtime_fingerprint: wire.runtime_fingerprint,
            build_lock_sha256: wire.build_lock_sha256,
            php_version: wire.php_version,
            sapi: wire.sapi,
            thread_model: wire.thread_model,
            target: wire.target,
            extensions: wire.extensions,
            artifacts: wire.artifacts,
            artifact_digests: wire.artifact_digests,
            provenance: wire.provenance,
        };
        metadata.validate()?;
        Ok(metadata)
    }
}

pub(crate) struct SchemaJsonObject {
    pub(crate) schema_version: u32,
    fields: BTreeMap<String, Box<RawValue>>,
}

impl SchemaJsonObject {
    pub(crate) fn from_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }

    pub(crate) fn take(&mut self, field: &str) -> Option<Box<RawValue>> {
        self.fields.remove(field)
    }

    pub(crate) fn reject_unknown(&self, fields: &[&str]) -> Result<(), serde_json::Error> {
        if let Some(field) = self
            .fields
            .keys()
            .find(|field| !fields.contains(&field.as_str()))
        {
            return Err(<serde_json::Error as de::Error>::custom(format!(
                "unknown field `{field}`"
            )));
        }

        Ok(())
    }
}

impl<'de> Deserialize<'de> for SchemaJsonObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SchemaJsonObjectVisitor;

        impl<'de> de::Visitor<'de> for SchemaJsonObjectVisitor {
            type Value = SchemaJsonObject;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with one schema_version field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut schema_version = None;
                let mut fields = BTreeMap::new();
                while let Some((field, value)) = map.next_entry::<String, Box<RawValue>>()? {
                    if field == "schema_version" {
                        if schema_version.is_some() {
                            return Err(de::Error::duplicate_field("schema_version"));
                        }
                        schema_version =
                            Some(serde_json::from_str(value.get()).map_err(de::Error::custom)?);
                    } else if fields.insert(field.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("duplicate field `{field}`")));
                    }
                }

                Ok(SchemaJsonObject {
                    schema_version: schema_version
                        .ok_or_else(|| de::Error::missing_field("schema_version"))?,
                    fields,
                })
            }
        }

        deserializer.deserialize_map(SchemaJsonObjectVisitor)
    }
}

fn required_profile_field<T>(
    value: Option<T>,
    field: &'static str,
) -> Result<T, RuntimeProfileJsonError> {
    value.ok_or(RuntimeProfileJsonError::Invalid(
        RuntimeProfileError::MissingField { field },
    ))
}

fn parse_required_profile_json<T>(
    value: Option<Box<RawValue>>,
    field: &'static str,
) -> Result<T, RuntimeProfileJsonError>
where
    T: for<'de> Deserialize<'de>,
{
    let value = required_profile_field(value, field)?;
    serde_json::from_str(value.get()).map_err(RuntimeProfileJsonError::Json)
}

fn validate_nonempty(field: &'static str, value: &str) -> Result<(), RuntimeProfileError> {
    if value.trim().is_empty() {
        return Err(RuntimeProfileError::EmptyField { field });
    }

    if value.contains('\0') {
        return Err(RuntimeProfileError::ContainsNul { field });
    }

    Ok(())
}

fn validate_sha256(field: &'static str, value: &str) -> Result<(), RuntimeProfileError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(RuntimeProfileError::InvalidDigest { field });
    }

    Ok(())
}

/// Error returned when runtime profile metadata is invalid.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuntimeProfileError {
    /// A required current-schema field is missing.
    MissingField {
        /// Missing field name.
        field: &'static str,
    },
    /// The runtime target triple is invalid.
    InvalidTarget(RuntimeTargetTripleError),
    /// A required metadata field is empty.
    EmptyField {
        /// Metadata field name.
        field: &'static str,
    },
    /// A metadata field contains a NUL byte.
    ContainsNul {
        /// Metadata field name.
        field: &'static str,
    },
    /// A required SHA-256 digest is not lowercase hexadecimal.
    InvalidDigest {
        /// Metadata field name.
        field: &'static str,
    },
    /// The serialized metadata uses an unsupported schema version.
    UnsupportedSchemaVersion {
        /// Highest schema version understood by this crate.
        expected: u32,
        /// Schema version in the input.
        found: u32,
    },
    /// A source input contains an invalid extension name.
    ExtensionResolution(ExtensionResolutionError),
    /// A resolved extension entry is not canonical.
    InvalidResolvedExtension {
        /// Position of the invalid extension in the serialized collection.
        index: usize,
        /// Invalid extension name.
        name: String,
        /// Canonical-name validation failure.
        error: PhpExtensionNameError,
    },
    /// An extension has no source information.
    EmptyExtensionSources {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// An extension's sources are unsorted or duplicated.
    UnsortedOrDuplicateSources {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// A requested extension carries the provider-only `dependency` source.
    DependencyRequested {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// A built extension is a dependency and also carries a requesting source.
    DependencyMixedWithRequest {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// A built extension's origin disagrees with whether it has an artifact.
    ExtensionOriginMismatch {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// A built extension's version is empty, padded, or has control characters.
    InvalidExtensionVersion {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// An extension artifact location is empty, padded, or has control characters.
    InvalidExtensionArtifactLocation,
    /// Two extension entries have the same canonical name.
    DuplicateExtension {
        /// Extension name without the `ext-` prefix.
        name: String,
    },
    /// Extension entries are not sorted by canonical name.
    ExtensionsNotSorted {
        /// Name that appeared first.
        previous: String,
        /// Name that appeared after it.
        current: String,
    },
    /// An artifact reference is unsafe for a runtime bundle.
    InvalidArtifactReference(ArtifactReferenceError),
}

impl fmt::Display for RuntimeProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField { field } => {
                write!(formatter, "missing required runtime profile field {field}")
            }
            Self::InvalidTarget(error) => error.fmt(formatter),
            Self::EmptyField { field } => write!(formatter, "{field} must not be empty"),
            Self::ContainsNul { field } => write!(formatter, "{field} must not contain NUL"),
            Self::InvalidDigest { field } => {
                write!(formatter, "{field} must be a lowercase SHA-256 digest")
            }
            Self::UnsupportedSchemaVersion { expected, found } => write!(
                formatter,
                "unsupported runtime profile schema version {found}; expected {expected}"
            ),
            Self::ExtensionResolution(error) => error.fmt(formatter),
            Self::InvalidResolvedExtension { index, name, error } => {
                write!(
                    formatter,
                    "invalid resolved extension at index {index} ({name:?}): {error}"
                )
            }
            Self::EmptyExtensionSources { name } => {
                write!(formatter, "resolved extension {name:?} has no sources")
            }
            Self::UnsortedOrDuplicateSources { name } => write!(
                formatter,
                "resolved extension {name:?} has unsorted or duplicate sources"
            ),
            Self::DependencyRequested { name } => write!(
                formatter,
                "requested extension {name:?} carries the provider-only dependency source"
            ),
            Self::DependencyMixedWithRequest { name } => write!(
                formatter,
                "built extension {name:?} is a dependency and also has a requesting source"
            ),
            Self::ExtensionOriginMismatch { name } => write!(
                formatter,
                "built extension {name:?} has an origin that disagrees with its artifact"
            ),
            Self::InvalidExtensionVersion { name } => write!(
                formatter,
                "built extension {name:?} has an empty, padded, or control-character version"
            ),
            Self::InvalidExtensionArtifactLocation => formatter.write_str(
                "extension artifact location must be nonempty with no surrounding whitespace or control characters",
            ),
            Self::DuplicateExtension { name } => {
                write!(formatter, "resolved extensions contain duplicate {name:?}")
            }
            Self::ExtensionsNotSorted { previous, current } => write!(
                formatter,
                "resolved extensions are not sorted: {previous:?} appears before {current:?}"
            ),
            Self::InvalidArtifactReference(error) => error.fmt(formatter),
        }
    }
}

impl Error for RuntimeProfileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidTarget(error) => Some(error),
            Self::ExtensionResolution(error) => Some(error),
            Self::InvalidArtifactReference(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ExtensionResolutionError> for RuntimeProfileError {
    fn from(error: ExtensionResolutionError) -> Self {
        Self::ExtensionResolution(error)
    }
}

impl From<RuntimeTargetTripleError> for RuntimeProfileError {
    fn from(error: RuntimeTargetTripleError) -> Self {
        Self::InvalidTarget(error)
    }
}

impl From<ArtifactReferenceError> for RuntimeProfileError {
    fn from(error: ArtifactReferenceError) -> Self {
        Self::InvalidArtifactReference(error)
    }
}

/// Error returned while serializing or deserializing runtime profile JSON.
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeProfileJsonError {
    /// Serde JSON encoding or decoding failed.
    Json(serde_json::Error),
    /// JSON decoded, but the metadata violated a runtime-profile invariant.
    Invalid(RuntimeProfileError),
}

impl fmt::Display for RuntimeProfileJsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(formatter),
            Self::Invalid(error) => error.fmt(formatter),
        }
    }
}

impl Error for RuntimeProfileJsonError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Invalid(error) => Some(error),
        }
    }
}

impl From<RuntimeProfileError> for RuntimeProfileJsonError {
    fn from(error: RuntimeProfileError) -> Self {
        Self::Invalid(error)
    }
}

#[cfg(test)]
mod preset_tests {
    use super::{ExtensionInputs, ExtensionPreset};

    #[test]
    fn none_is_empty_and_tiers_are_nested_and_sorted() {
        assert!(ExtensionPreset::None.extensions().is_empty());

        let basic = ExtensionPreset::Basic.extensions();
        let common = ExtensionPreset::Common.extensions();
        let bulk = ExtensionPreset::Bulk.extensions();

        // Each tier contains the smaller one, and each list is sorted + unique.
        for (inner, outer) in [(&basic, &common), (&common, &bulk)] {
            for name in inner {
                assert!(outer.contains(name), "{name} missing from the wider tier");
            }
            assert!(
                outer.windows(2).all(|w| w[0] < w[1]),
                "tier not sorted+unique"
            );
        }
        assert!(basic.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn from_preset_fills_the_baseline_and_resolves() {
        let inputs = ExtensionInputs::from_preset(ExtensionPreset::Common);
        assert!(inputs.composer_required.is_empty());
        assert!(inputs.explicit_additions.is_empty());
        assert!(inputs.baseline.iter().any(|name| name == "curl"));

        let resolved = inputs.resolve().expect("a preset resolves");
        assert!(
            resolved
                .iter()
                .any(|extension| extension.name() == "openssl")
        );
    }
}
