//! Metadata and extension resolution for a built PHP runtime.
//!
//! This module works purely on configuration and JSON metadata without
//! building or running PHP:
//!
//! - [`ExtensionInputs`] and [`ExtensionPreset`] merge extension lists from
//!   presets, Composer's `ext-*` requirements, and explicit config into a
//!   sorted [`ResolvedExtensions`] list.
//! - [`RuntimeTargetTriple`] parses and inspects Rust target triples such as
//!   `"aarch64-apple-darwin"` or `"x86_64-unknown-linux-gnu"`.
//! - [`RuntimeProfileMetadata`] serializes and validates the complete JSON
//!   manifest for a built PHP runtime (PHP version, target, compiled
//!   extensions, relative file paths, SHA-256 digests, and builder provenance).

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::php_extension::{
    BuiltExtension, BuiltExtensionWire, BuiltExtensions, PhpExtensionName, PhpExtensionNameError,
};

/// Current JSON schema version for [`RuntimeProfileMetadata`].
pub const RUNTIME_PROFILE_METADATA_SCHEMA_VERSION: u32 = 5;

/// Explains why a PHP extension was included in a runtime build.
///
/// Variant order matches the serialized order inside an extension's `sources`
/// array and affects runtime build-lock digests.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionSource {
    /// Included by a starting baseline or [`ExtensionPreset`].
    Baseline,
    /// Required by the project's `composer.json` (`ext-*` entries).
    Composer,
    /// Added explicitly by project or host configuration.
    Explicit,
    /// Pulled in automatically because another selected extension depends on
    /// it. Never requested directly in [`ExtensionInputs`].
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

/// Unnormalized PHP extension lists collected from a baseline preset,
/// Composer requirements, and explicit project additions.
///
/// Call [`ExtensionInputs::resolve`] to lowercase names, strip Composer's
/// `ext-` prefix, deduplicate overlaps, and produce a deterministic sorted
/// [`ResolvedExtensions`] list that tracks which sources asked for each
/// extension.
///
/// ```rust
/// use ripht_runtime_manifest::{ExtensionInputs, ExtensionSource};
///
/// let resolved = ExtensionInputs {
///     baseline: vec!["curl".into(), "PDO_MYSQL".into()],
///     composer_required: vec!["ext-mbstring".into(), "ext-pdo_mysql".into()],
///     explicit_additions: vec!["redis".into(), "curl".into()],
/// }
/// .resolve()?;
///
/// let pdo = resolved.iter().find(|ext| ext.name() == "pdo_mysql").unwrap();
/// assert_eq!(pdo.sources(), &[ExtensionSource::Baseline, ExtensionSource::Composer]);
///
/// let names: Vec<&str> = resolved.iter().map(|ext| ext.name().as_str()).collect();
/// assert_eq!(names, vec!["curl", "mbstring", "pdo_mysql", "redis"]);
/// # Ok::<(), ripht_runtime_manifest::ExtensionResolutionError>(())
/// ```
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExtensionInputs {
    /// Extensions included by the starting baseline or [`ExtensionPreset`]
    /// (bare names without `ext-`).
    pub baseline: Vec<String>,
    /// Extensions required by `composer.json` (accepts both `ext-mbstring` and
    /// `mbstring`).
    pub composer_required: Vec<String>,
    /// Additional extensions requested directly by project or host config
    /// (bare names without `ext-`).
    pub explicit_additions: Vec<String>,
}

impl ExtensionInputs {
    /// Creates an empty set of extension inputs.
    pub const fn new() -> Self {
        Self {
            baseline: Vec::new(),
            composer_required: Vec::new(),
            explicit_additions: Vec::new(),
        }
    }

    /// Normalizes, deduplicates, and sorts all requested extension names.
    ///
    /// Trims surrounding whitespace and lowercases every input. Composer's
    /// `ext-` prefix is stripped from [`composer_required`](Self::composer_required)
    /// entries and rejected in [`baseline`](Self::baseline) and
    /// [`explicit_additions`](Self::explicit_additions). Returns extensions
    /// sorted alphabetically by canonical name, with each extension's
    /// [`ExtensionSource`] list sorted in enum order.
    ///
    /// # Errors
    ///
    /// Returns [`ExtensionResolutionError::InvalidName`] if any input is empty,
    /// uses `ext-` outside `composer_required`, or contains characters outside
    /// `[a-z0-9_]`.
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

/// Named starting PHP extension bundle, mirroring `static-php-cli`'s
/// distribution tiers (`None`, `Basic`, `Common`, `Bulk`).
///
/// Pass a preset to [`ExtensionInputs::from_preset`] to populate
/// [`ExtensionInputs::baseline`], then append any project-specific extensions
/// to [`ExtensionInputs::explicit_additions`]. Each tier is a superset of the
/// tier before it.
///
/// ```rust
/// use ripht_runtime_manifest::{ExtensionInputs, ExtensionPreset};
///
/// let mut inputs = ExtensionInputs::from_preset(ExtensionPreset::Common);
/// inputs.explicit_additions.push("redis".into());
///
/// let resolved = inputs.resolve()?;
/// assert!(resolved.iter().any(|ext| ext.name() == "opcache"));
/// assert!(resolved.iter().any(|ext| ext.name() == "redis"));
/// # Ok::<(), ripht_runtime_manifest::ExtensionResolutionError>(())
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtensionPreset {
    /// No extensions — bare PHP core only.
    None,
    /// Core essentials (`ctype`, `filter`, `mbstring`, `openssl`, `pdo`,
    /// `pdo_sqlite`, `sqlite3`, `tokenizer`).
    Basic,
    /// Typical web-app set: [`Basic`](Self::Basic) plus `bcmath`, `curl`,
    /// `dom`, `fileinfo`, `gd`, `iconv`, `opcache`, `pdo_mysql`, `phar`,
    /// `session`, `simplexml`, `sockets`, `xml`, and `zlib`.
    Common,
    /// Broad set: [`Common`](Self::Common) plus `bz2`, `exif`, `ffi`, `gmp`,
    /// `intl`, `readline`, `redis`, `sodium`, and `zip`.
    Bulk,
}

impl ExtensionPreset {
    /// Returns the sorted canonical extension names included in this preset.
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
    /// Creates inputs with [`ExtensionInputs::baseline`] populated from
    /// `preset` and empty `composer_required` and `explicit_additions` lists.
    #[must_use]
    pub fn from_preset(preset: ExtensionPreset) -> Self {
        Self {
            baseline: preset.extensions().into_iter().map(str::to_owned).collect(),
            ..Self::new()
        }
    }
}

/// One requested PHP extension after name normalization and source merging.
///
/// Represents an extension *requested* before a build runs; for an extension
/// actually compiled into a built PHP binary, see [`BuiltExtension`].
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
    /// Returns the canonical lowercase extension name.
    pub fn name(&self) -> &PhpExtensionName {
        &self.name
    }

    /// Returns the sorted list of input sources that requested this extension.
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

/// Alphabetically sorted, deduplicated PHP extensions requested for a build.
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
    /// Returns the number of requested extensions.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if no extensions were requested.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the requested extensions sorted by canonical name.
    pub fn as_slice(&self) -> &[ResolvedExtension] {
        &self.0
    }

    /// Iterates over the requested extensions sorted by canonical name.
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

/// Error returned when an input extension name in [`ExtensionInputs`] is
/// invalid.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExtensionNameError {
    /// The input was empty or contained only whitespace (or only `"ext-"`).
    Empty {
        /// Which input list contained the invalid name.
        source: ExtensionSource,
    },
    /// A [`baseline`](ExtensionInputs::baseline) or
    /// [`explicit_additions`](ExtensionInputs::explicit_additions) entry used
    /// Composer's `ext-` prefix.
    Prefixed {
        /// Which input list contained the invalid name.
        source: ExtensionSource,
    },
    /// The name contained a character outside `[a-z0-9_]` after lowercasing.
    InvalidCharacter {
        /// Which input list contained the invalid name.
        source: ExtensionSource,
        /// First invalid character encountered.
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

/// Error returned by [`ExtensionInputs::resolve`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExtensionResolutionError {
    /// One input extension name failed validation.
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

/// PHP SAPI compiled into a Ripht runtime.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSapi {
    /// Statically linked PHP `embed` SAPI used inside Ripht server and worker
    /// binaries.
    Embed,
}

/// Threading model of a PHP build.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadModel {
    /// Non-thread-safe (NTS) PHP: one request runs at a time per process, and
    /// concurrency comes from multiple worker processes.
    Nts,
}

/// Validated Rust target triple identifying the platform a PHP runtime or
/// build tool runs on (such as `"aarch64-apple-darwin"`,
/// `"x86_64-unknown-linux-gnu"`, or `"x86_64-pc-windows-msvc"`).
///
/// Must have at least three non-empty `-`-separated segments made of lowercase
/// ASCII letters, digits, `_`, or `.`, with no surrounding whitespace.
///
/// ```rust
/// use ripht_runtime_manifest::RuntimeTargetTriple;
///
/// let mac = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
/// assert_eq!(mac.arch(), "aarch64");
/// assert_eq!(mac.os(), Some("macos"));
/// assert_eq!(mac.environment(), None);
///
/// let win = RuntimeTargetTriple::new("x86_64-pc-windows-msvc")?;
/// assert_eq!(win.arch(), "x86_64");
/// assert_eq!(win.os(), Some("windows"));
/// assert_eq!(win.environment(), Some("msvc"));
///
/// assert!(RuntimeTargetTriple::new("not-a-triple-with-UPPER").is_err());
/// # Ok::<(), ripht_runtime_manifest::RuntimeTargetTripleError>(())
/// ```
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
    /// Parses and validates a Rust target triple (for example,
    /// `"x86_64-unknown-linux-gnu"`).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeTargetTripleError`] if `triple` has fewer than three
    /// `-`-separated segments, empty segments, surrounding whitespace, NUL
    /// bytes, or uppercase/unsupported characters.
    pub fn new(triple: impl Into<String>) -> Result<Self, RuntimeTargetTripleError> {
        let target = Self {
            triple: triple.into(),
        };
        target.validate()?;
        Ok(target)
    }

    /// Returns the full target triple string.
    pub fn triple(&self) -> &str {
        &self.triple
    }

    /// Returns the leading CPU architecture segment (such as `"aarch64"` or
    /// `"x86_64"`).
    pub fn arch(&self) -> &str {
        self.triple.split('-').next().unwrap_or_default()
    }

    /// Returns Ripht's normalized OS name (`"macos"`, `"linux"`, or
    /// `"windows"`), or `None` for other operating systems.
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

    /// Returns the ABI environment suffix (`"gnu"`, `"musl"`, or `"msvc"`)
    /// when the triple ends with one.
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

/// Error returned when a string is not a valid Rust target triple.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeTargetTripleError {
    /// The rejected target triple string.
    pub triple: String,
}

impl fmt::Display for RuntimeTargetTripleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid target triple {:?}", self.triple)
    }
}

impl Error for RuntimeTargetTripleError {}

/// Safe, normalized relative path to a file or directory inside a runtime
/// bundle (using `/` separators, with no absolute root or `..` traversal).
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ArtifactReference(String);

impl ArtifactReference {
    /// Validates and normalizes a bundle-relative path, replacing `\` with `/`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactReferenceError`] if the path is empty, contains NUL
    /// bytes, is absolute or drive-qualified, contains `..`, or has empty or
    /// `.` segments.
    pub fn new(reference: impl Into<String>) -> Result<Self, ArtifactReferenceError> {
        let reference = reference.into().replace('\\', "/");
        validate_artifact_reference(&reference)?;
        Ok(Self(reference))
    }

    /// Returns the normalized `/`-separated relative path.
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

/// Error returned when a runtime-bundle path is unsafe or non-canonical.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ArtifactReferenceError {
    /// The path is empty.
    Empty,
    /// The path contains a NUL byte.
    ContainsNul,
    /// The path is absolute (starts with `/`, a Windows drive letter, or UNC
    /// syntax).
    Absolute,
    /// The path contains a `..` segment that could escape the bundle root.
    Traversal,
    /// The path contains an empty segment (`//`), `.` segment, or unnormalized
    /// backslash when deserialized.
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

/// Bundle-relative paths to the PHP prefix, worker binary, and PHP CLI binary
/// inside a built runtime directory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeArtifacts {
    prefix: ArtifactReference,
    worker: ArtifactReference,
    php: ArtifactReference,
}

/// Lowercase SHA-256 hex digests of the worker and PHP CLI binaries in a built
/// runtime directory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeArtifactDigests {
    worker: String,
    php: String,
}

impl RuntimeArtifactDigests {
    /// Creates validated lowercase SHA-256 digests for the worker and PHP CLI
    /// executables.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError::InvalidDigest`] if either digest is not
    /// a 64-character lowercase hex string.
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

    /// Returns the lowercase SHA-256 hex digest of the worker binary.
    pub fn worker(&self) -> &str {
        &self.worker
    }

    /// Returns the lowercase SHA-256 hex digest of the PHP CLI binary.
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
    /// Creates validated relative paths for the PHP installation prefix,
    /// worker binary, and PHP CLI binary.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactReferenceError`] if any path is unsafe or invalid.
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

    /// Returns the bundle-relative path to the static PHP prefix directory.
    pub fn prefix(&self) -> &ArtifactReference {
        &self.prefix
    }

    /// Returns the bundle-relative path to the worker executable.
    pub fn worker(&self) -> &ArtifactReference {
        &self.worker
    }

    /// Returns the bundle-relative path to the `php` CLI executable.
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

/// Build-tool and source digests describing how a PHP runtime was built.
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
    /// Creates provenance for a builder name (such as `"static-php-cli"`),
    /// without storing machine-specific paths.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError::EmptyField`] or
    /// [`RuntimeProfileError::ContainsNul`] if `provider` is blank or contains
    /// a NUL byte.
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

    /// Attaches the builder version string.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if `version` is blank or contains a NUL
    /// byte.
    pub fn with_provider_version(
        mut self,
        version: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let version = version.into();
        validate_nonempty("provenance.provider_version", &version)?;
        self.provider_version = Some(version);
        Ok(self)
    }

    /// Attaches the PHP source digest.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if `digest` is blank or contains a NUL
    /// byte.
    pub fn with_source_digest(
        mut self,
        digest: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let digest = digest.into();
        validate_nonempty("provenance.source_digest", &digest)?;
        self.source_digest = Some(digest);
        Ok(self)
    }

    /// Attaches the SHA-256 digest of the static-PHP link plan.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if `digest` is blank or contains a NUL
    /// byte.
    pub fn with_link_plan_digest(
        mut self,
        digest: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let digest = digest.into();
        validate_nonempty("provenance.link_plan_digest", &digest)?;
        self.link_plan_digest = Some(digest);
        Ok(self)
    }

    /// Returns the builder identifier (for example, `"static-php-cli"`).
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the builder version string, if recorded.
    pub fn provider_version(&self) -> Option<&str> {
        self.provider_version.as_deref()
    }

    /// Returns the PHP source digest, if recorded.
    pub fn source_digest(&self) -> Option<&str> {
        self.source_digest.as_deref()
    }

    /// Returns the link-plan digest, if recorded.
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

/// Complete, validated JSON metadata describing one built PHP runtime.
///
/// Records the PHP version, target triple, SAPI, thread model, compiled
/// extensions, relative paths and SHA-256 digests of the runtime files, and
/// builder provenance. Use [`to_json`](Self::to_json) and
/// [`from_json`](Self::from_json) for deterministic serialization and
/// schema-version checking.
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
    /// Creates and validates metadata for a built PHP runtime.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if any digest, target triple, extension
    /// record, artifact path, or required string field fails validation.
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

    /// Re-validates all schema version, digest, target, extension, and path
    /// invariants.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if any field fails validation.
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

    /// Validates and serializes this metadata as deterministic pretty-printed
    /// JSON.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileJsonError::Invalid`] if validation fails, or
    /// [`RuntimeProfileJsonError::Json`] if JSON serialization fails.
    pub fn to_json(&self) -> Result<String, RuntimeProfileJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(RuntimeProfileJsonError::Json)
    }

    /// Parses and validates runtime metadata from JSON.
    ///
    /// Checks `schema_version` against
    /// [`RUNTIME_PROFILE_METADATA_SCHEMA_VERSION`] before validating fields,
    /// and rejects unknown or duplicate JSON keys.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileJsonError::Json`] for malformed JSON or unknown
    /// fields, or [`RuntimeProfileJsonError::Invalid`] when `schema_version` or
    /// any field value is rejected.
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

    /// Returns the content fingerprint identifying this built runtime.
    pub fn runtime_fingerprint(&self) -> &str {
        &self.runtime_fingerprint
    }

    /// Returns the lowercase SHA-256 hex digest of the runtime build lock.
    pub fn build_lock_sha256(&self) -> &str {
        &self.build_lock_sha256
    }

    /// Returns the compiled PHP version string (for example, `"8.5.14"`).
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the compiled PHP SAPI.
    pub fn sapi(&self) -> RuntimeSapi {
        self.sapi
    }

    /// Returns the PHP threading model.
    pub fn thread_model(&self) -> ThreadModel {
        self.thread_model
    }

    /// Returns the platform target triple this runtime was built for.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns all PHP extensions compiled into this runtime, sorted by name.
    pub fn extensions(&self) -> &BuiltExtensions {
        &self.extensions
    }

    /// Returns the bundle-relative paths to the prefix, worker, and PHP CLI.
    pub fn artifacts(&self) -> &RuntimeArtifacts {
        &self.artifacts
    }

    /// Returns the SHA-256 digests of the worker and PHP CLI binaries.
    pub fn artifact_digests(&self) -> &RuntimeArtifactDigests {
        &self.artifact_digests
    }

    /// Returns builder and source provenance for this runtime.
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

/// Error returned when [`RuntimeProfileMetadata`] or one of its nested fields
/// fails validation.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuntimeProfileError {
    /// A required field is missing from the JSON object.
    MissingField {
        /// Name of the missing field.
        field: &'static str,
    },
    /// The runtime target triple is invalid.
    InvalidTarget(RuntimeTargetTripleError),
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
    /// A required SHA-256 digest is not a 64-character lowercase hex string.
    InvalidDigest {
        /// Name of the digest field.
        field: &'static str,
    },
    /// The JSON uses a `schema_version` other than
    /// [`RUNTIME_PROFILE_METADATA_SCHEMA_VERSION`].
    UnsupportedSchemaVersion {
        /// Schema version expected by this crate.
        expected: u32,
        /// Schema version found in the input.
        found: u32,
    },
    /// One extension name in [`ExtensionInputs`] failed validation.
    ExtensionResolution(ExtensionResolutionError),
    /// A serialized extension entry has a non-canonical name.
    InvalidResolvedExtension {
        /// Zero-based index of the invalid entry in the JSON array.
        index: usize,
        /// Invalid extension name.
        name: String,
        /// Why the name was rejected.
        error: PhpExtensionNameError,
    },
    /// An extension entry lists no sources.
    EmptyExtensionSources {
        /// Canonical extension name.
        name: String,
    },
    /// An extension entry's `sources` array is unsorted or has duplicates.
    UnsortedOrDuplicateSources {
        /// Canonical extension name.
        name: String,
    },
    /// A requested extension in [`ResolvedExtensions`] lists
    /// [`ExtensionSource::Dependency`], which is valid only on built records.
    DependencyRequested {
        /// Canonical extension name.
        name: String,
    },
    /// A [`BuiltExtension`] lists [`ExtensionSource::Dependency`] alongside a
    /// requesting source (`Baseline`, `Composer`, or `Explicit`).
    DependencyMixedWithRequest {
        /// Canonical extension name.
        name: String,
    },
    /// A [`BuiltExtension`]'s [`ExtensionOrigin`](crate::ExtensionOrigin)
    /// disagrees with whether an [`ExtensionArtifact`](crate::ExtensionArtifact)
    /// is present (`Builtin` must have `None`; `ThirdParty` must have `Some`).
    ExtensionOriginMismatch {
        /// Canonical extension name.
        name: String,
    },
    /// A [`BuiltExtension`]'s version string is empty, has surrounding
    /// whitespace, or contains control characters.
    InvalidExtensionVersion {
        /// Canonical extension name.
        name: String,
    },
    /// An [`ExtensionArtifact`](crate::ExtensionArtifact) location is empty,
    /// has surrounding whitespace, or contains control characters.
    InvalidExtensionArtifactLocation,
    /// Two extension entries share the same canonical name.
    DuplicateExtension {
        /// Duplicated extension name.
        name: String,
    },
    /// Extension entries are not sorted alphabetically by canonical name.
    ExtensionsNotSorted {
        /// Extension name that appeared first.
        previous: String,
        /// Out-of-order extension name that appeared after it.
        current: String,
    },
    /// An artifact path is unsafe or non-canonical.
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

/// Error returned by [`RuntimeProfileMetadata::to_json`] and
/// [`RuntimeProfileMetadata::from_json`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeProfileJsonError {
    /// JSON syntax, type, or unknown-field error from `serde_json`.
    Json(serde_json::Error),
    /// JSON parsed, but the metadata failed validation.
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
