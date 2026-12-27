//! Validated names and build records for statically compiled PHP extensions.
//!
//! [`PhpExtensionName`] represents a canonical PHP extension name such as
//! `"pdo_mysql"` or `"mbstring"`. [`BuiltExtension`] and [`BuiltExtensions`]
//! record the extensions actually compiled into a static PHP build — whether
//! each came from PHP's own source tree or a third-party package, why it was
//! included, and (for third-party packages) the SHA-256 of the source archive.
//!
//! For the list of extensions *requested* before a build runs, see
//! [`ExtensionInputs`](crate::ExtensionInputs) and
//! [`ResolvedExtensions`](crate::ResolvedExtensions).

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

use crate::runtime_profile::{ExtensionSource, RuntimeProfileError};

/// Canonical PHP extension name: lowercase ASCII `[a-z0-9_]` with no `ext-`
/// prefix.
///
/// Matches the lowercase spelling PHP reports from `get_loaded_extensions()`
/// (for example, `"mbstring"`, `"pdo_mysql"`, `"redis"`). To normalize mixed
/// case or strip Composer's `ext-` prefix from user input, use
/// [`ExtensionInputs::resolve`](crate::ExtensionInputs::resolve).
///
/// ```rust
/// use ripht_runtime_manifest::{PhpExtensionName, PhpExtensionNameError};
///
/// let name = PhpExtensionName::new("pdo_mysql")?;
/// assert_eq!(name.as_str(), "pdo_mysql");
///
/// assert_eq!(
///     PhpExtensionName::new("ext-mbstring"),
///     Err(PhpExtensionNameError::Prefixed)
/// );
/// assert_eq!(
///     PhpExtensionName::new("PDO_MySQL"),
///     Err(PhpExtensionNameError::InvalidCharacter { character: 'P' })
/// );
/// # Ok::<(), PhpExtensionNameError>(())
/// ```
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct PhpExtensionName(String);

impl PhpExtensionName {
    /// Validates a canonical extension name (`[a-z0-9_]`, no `ext-` prefix).
    ///
    /// # Errors
    ///
    /// Returns [`PhpExtensionNameError`] if `name` is empty, starts with
    /// `"ext-"`, or contains characters outside `[a-z0-9_]`. Use
    /// [`ExtensionInputs::resolve`](crate::ExtensionInputs::resolve) to
    /// normalize human- or Composer-supplied names first.
    pub fn new(name: impl Into<String>) -> Result<Self, PhpExtensionNameError> {
        let name = name.into();

        if name.is_empty() {
            return Err(PhpExtensionNameError::Empty);
        }

        if name.starts_with("ext-") {
            return Err(PhpExtensionNameError::Prefixed);
        }

        if let Some(character) = name.chars().find(|character| {
            !(character.is_ascii_lowercase() || character.is_ascii_digit() || *character == '_')
        }) {
            return Err(PhpExtensionNameError::InvalidCharacter { character });
        }

        Ok(Self(name))
    }

    /// Returns the canonical extension name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for PhpExtensionName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl fmt::Display for PhpExtensionName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for PhpExtensionName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Lets an ordered collection of names answer a lookup by `&str`, for example
/// `BTreeSet<PhpExtensionName>::contains("igbinary")`.
///
/// `Eq` and `Ord` compare the inner string, so they agree with `str`'s, which is
/// what [`Borrow`] requires. The type implements no `Hash`, so this serves
/// `BTreeSet` and `BTreeMap` lookups only.
impl Borrow<str> for PhpExtensionName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for PhpExtensionName {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for PhpExtensionName {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Error returned when a string is not a canonical PHP extension name.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PhpExtensionNameError {
    /// The name is empty.
    Empty,
    /// The name starts with Composer's `ext-` prefix instead of using the bare
    /// extension name.
    Prefixed,
    /// The name contains a character outside lowercase ASCII `[a-z0-9_]`.
    InvalidCharacter {
        /// First invalid character encountered.
        character: char,
    },
}

impl fmt::Display for PhpExtensionNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("extension name is empty"),
            Self::Prefixed => formatter.write_str("canonical extension name has an ext- prefix"),
            Self::InvalidCharacter { character } => write!(
                formatter,
                "extension name contains invalid character {character:?}"
            ),
        }
    }
}

impl Error for PhpExtensionNameError {}

/// Whether a compiled PHP extension came from `php-src` or a third-party
/// package (such as PECL).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionOrigin {
    /// Bundled inside the PHP source tree (`php-src`); no separate source
    /// artifact is recorded.
    Builtin,
    /// Built from a separate third-party archive recorded alongside its SHA-256
    /// digest in [`ExtensionArtifact`].
    ThirdParty,
}

impl fmt::Display for ExtensionOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Builtin => "builtin",
            Self::ThirdParty => "third_party",
        })
    }
}

/// SHA-256 digest and source location for a third-party PHP extension archive.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExtensionArtifact {
    sha256: String,
    location: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtensionArtifactWire {
    sha256: String,
    location: String,
}

impl<'de> Deserialize<'de> for ExtensionArtifact {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ExtensionArtifactWire::deserialize(deserializer)?;
        Self::new(wire.sha256, wire.location).map_err(de::Error::custom)
    }
}

impl ExtensionArtifact {
    /// Creates a validated artifact record from a lowercase 64-character
    /// SHA-256 hex digest and its source location.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError::InvalidDigest`] if `sha256` is not a
    /// 64-character lowercase hex string, or
    /// [`RuntimeProfileError::InvalidExtensionArtifactLocation`] if `location`
    /// is empty, has surrounding whitespace, or contains control characters.
    pub fn new(
        sha256: impl Into<String>,
        location: impl Into<String>,
    ) -> Result<Self, RuntimeProfileError> {
        let artifact = Self {
            sha256: sha256.into(),
            location: location.into(),
        };

        artifact.validate()?;

        Ok(artifact)
    }

    /// Returns the lowercase SHA-256 hex digest of the extension archive.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Returns the URL or builder-recorded location the archive came from.
    pub fn location(&self) -> &str {
        &self.location
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(RuntimeProfileError::InvalidDigest {
                field: "extensions[].artifact.sha256",
            });
        }

        if self.location.is_empty()
            || self.location.trim() != self.location
            || self.location.chars().any(char::is_control)
        {
            return Err(RuntimeProfileError::InvalidExtensionArtifactLocation);
        }

        Ok(())
    }
}

/// Record of one PHP extension compiled into a static PHP build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BuiltExtension {
    name: PhpExtensionName,
    sources: Vec<ExtensionSource>,
    origin: ExtensionOrigin,
    version: Option<String>,
    artifact: Option<ExtensionArtifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuiltExtensionWire {
    name: String,
    sources: Vec<ExtensionSource>,
    origin: ExtensionOrigin,
    version: Option<String>,
    artifact: Option<ExtensionArtifact>,
}

impl<'de> Deserialize<'de> for BuiltExtension {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = BuiltExtensionWire::deserialize(deserializer)?;
        Self::from_wire(wire, 0).map_err(de::Error::custom)
    }
}

impl BuiltExtension {
    /// Creates a record for an extension bundled with the PHP source tree.
    ///
    /// `sources` are sorted and deduplicated automatically. Pass `version` when
    /// the builder tracks a version string (typically the PHP release version),
    /// or `None` when omitted.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if `sources` is empty, mixes
    /// [`ExtensionSource::Dependency`] with a requesting source, or `version`
    /// is empty, padded with whitespace, or contains control characters.
    pub fn builtin(
        name: PhpExtensionName,
        sources: impl IntoIterator<Item = ExtensionSource>,
        version: Option<String>,
    ) -> Result<Self, RuntimeProfileError> {
        Self::checked(name, sources, ExtensionOrigin::Builtin, version, None)
    }

    /// Creates a record for an extension compiled from a third-party archive.
    ///
    /// `sources` are sorted and deduplicated automatically.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError`] if `sources` is empty, mixes
    /// [`ExtensionSource::Dependency`] with a requesting source, `artifact` is
    /// invalid, or `version` is empty, padded, or contains control characters.
    pub fn third_party(
        name: PhpExtensionName,
        sources: impl IntoIterator<Item = ExtensionSource>,
        version: Option<String>,
        artifact: ExtensionArtifact,
    ) -> Result<Self, RuntimeProfileError> {
        Self::checked(
            name,
            sources,
            ExtensionOrigin::ThirdParty,
            version,
            Some(artifact),
        )
    }

    /// Returns the canonical extension name.
    pub fn name(&self) -> &PhpExtensionName {
        &self.name
    }

    /// Returns the sorted list of sources that caused this extension to be
    /// included in the build.
    pub fn sources(&self) -> &[ExtensionSource] {
        &self.sources
    }

    /// Returns whether this extension came from PHP's source tree or a
    /// third-party package.
    pub fn origin(&self) -> ExtensionOrigin {
        self.origin
    }

    /// Returns the builder-recorded version for this extension, if present.
    ///
    /// For built-in extensions this is the version assigned by the builder; for
    /// third-party extensions it is the package version recorded alongside the
    /// downloaded archive.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Returns the digest-pinned archive record for a third-party extension, or
    /// `None` for a built-in extension.
    pub fn artifact(&self) -> Option<&ExtensionArtifact> {
        self.artifact.as_ref()
    }

    fn checked(
        name: PhpExtensionName,
        sources: impl IntoIterator<Item = ExtensionSource>,
        origin: ExtensionOrigin,
        version: Option<String>,
        artifact: Option<ExtensionArtifact>,
    ) -> Result<Self, RuntimeProfileError> {
        let extension = Self {
            name,
            sources: sources
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            origin,
            version,
            artifact,
        };

        extension.validate()?;

        Ok(extension)
    }

    pub(crate) fn from_wire(
        wire: BuiltExtensionWire,
        index: usize,
    ) -> Result<Self, RuntimeProfileError> {
        let name = PhpExtensionName::new(wire.name.clone()).map_err(|error| {
            RuntimeProfileError::InvalidResolvedExtension {
                index,
                name: wire.name,
                error,
            }
        })?;
        let extension = Self {
            name,
            sources: wire.sources,
            origin: wire.origin,
            version: wire.version,
            artifact: wire.artifact,
        };

        extension.validate()?;

        Ok(extension)
    }

    fn validate(&self) -> Result<(), RuntimeProfileError> {
        let name = || self.name.as_str().to_owned();

        if self.sources.is_empty() {
            return Err(RuntimeProfileError::EmptyExtensionSources { name: name() });
        }

        if self.sources.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(RuntimeProfileError::UnsortedOrDuplicateSources { name: name() });
        }

        if self.sources.contains(&ExtensionSource::Dependency) && self.sources.len() != 1 {
            return Err(RuntimeProfileError::DependencyMixedWithRequest { name: name() });
        }

        match (self.origin, &self.artifact) {
            (ExtensionOrigin::Builtin, None) => {}
            (ExtensionOrigin::ThirdParty, Some(artifact)) => artifact.validate()?,
            (ExtensionOrigin::Builtin, Some(_)) | (ExtensionOrigin::ThirdParty, None) => {
                return Err(RuntimeProfileError::ExtensionOriginMismatch { name: name() });
            }
        }

        if let Some(version) = &self.version
            && (version.is_empty()
                || version.trim() != version
                || version.chars().any(char::is_control))
        {
            return Err(RuntimeProfileError::InvalidExtensionVersion { name: name() });
        }

        Ok(())
    }
}

/// Sorted, duplicate-free set of PHP extensions compiled into a static PHP
/// build.
///
/// Sorting by canonical name ensures identical extension sets serialize to
/// identical JSON bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct BuiltExtensions(Vec<BuiltExtension>);

impl<'de> Deserialize<'de> for BuiltExtensions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let extensions = Self(Vec::<BuiltExtension>::deserialize(deserializer)?);

        extensions.validate().map_err(de::Error::custom)?;

        Ok(extensions)
    }
}

impl BuiltExtensions {
    /// Sorts extension records by canonical name and rejects duplicate names.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeProfileError::DuplicateExtension`] if two records share
    /// the same canonical name, or any validation error from a record.
    pub fn new(
        extensions: impl IntoIterator<Item = BuiltExtension>,
    ) -> Result<Self, RuntimeProfileError> {
        let mut extensions = extensions.into_iter().collect::<Vec<_>>();

        extensions.sort_by(|left, right| left.name.cmp(&right.name));

        let extensions = Self(extensions);

        extensions.validate()?;

        Ok(extensions)
    }

    /// Returns the number of compiled extensions.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if no extensions are recorded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the compiled extensions sorted by canonical name.
    pub fn as_slice(&self) -> &[BuiltExtension] {
        &self.0
    }

    /// Iterates over the compiled extensions sorted by canonical name.
    pub fn iter(&self) -> impl Iterator<Item = &BuiltExtension> {
        self.0.iter()
    }

    pub(crate) fn from_ordered(
        extensions: Vec<BuiltExtension>,
    ) -> Result<Self, RuntimeProfileError> {
        let extensions = Self(extensions);

        extensions.validate()?;

        Ok(extensions)
    }

    pub(crate) fn validate(&self) -> Result<(), RuntimeProfileError> {
        for extension in &self.0 {
            extension.validate()?;
        }

        crate::runtime_profile::validate_sorted_unique_names(
            self.0.iter().map(|extension| extension.name.as_str()),
        )
    }
}

impl<'a> IntoIterator for &'a BuiltExtensions {
    type Item = &'a BuiltExtension;
    type IntoIter = std::slice::Iter<'a, BuiltExtension>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
