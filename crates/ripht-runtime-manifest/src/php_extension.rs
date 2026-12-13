//! Typed records for the PHP C extensions compiled into a static runtime.
//!
//! [`PhpExtensionName`] is the one validated spelling of an extension name.
//! [`BuiltExtension`] is what a runtime provider reports for one extension in
//! the static closure it compiled: why it is present, whether it is bundled with
//! PHP or supplied by a separate artifact, its version, and the digest-pinned
//! artifact when there is one.
//!
//! The requested selection carried by a runtime recipe stays a
//! [`ResolvedExtensions`](crate::ResolvedExtensions); this module describes the
//! result of building it.

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

use crate::runtime_profile::{ExtensionSource, RuntimeProfileError};

/// Canonical PHP extension name: lowercase `[a-z0-9_]`, no `ext-` prefix.
///
/// This is the spelling PHP reports from `get_loaded_extensions()` after
/// lowercasing, the spelling recorded in runtime profiles, and the spelling a
/// worker announces on the wire. `ripht-php-protocol` keeps its own inline
/// check because that crate has no manifest dependency; both accept exactly the
/// same names.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct PhpExtensionName(String);

impl PhpExtensionName {
    /// Validates one canonical extension name.
    ///
    /// The name must already be lowercase; use
    /// [`ExtensionInputs::resolve`](crate::ExtensionInputs::resolve) to
    /// normalize names supplied by a person.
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

    /// Returns the canonical name.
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
    /// The name includes Composer's `ext-` platform-package prefix.
    Prefixed,
    /// The name contains a character outside `[a-z0-9_]`.
    InvalidCharacter {
        /// First invalid character.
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

/// Where a compiled extension's code comes from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionOrigin {
    /// Compiled from the PHP source tree; the provider records no artifact of
    /// its own for it.
    Builtin,
    /// Compiled from a separate provider artifact, recorded with its digest.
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

/// Digest-pinned provider artifact that supplies one third-party extension.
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
    /// Creates an artifact reference from a lowercase SHA-256 and its location.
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

    /// Returns the lowercase SHA-256 of the artifact bytes.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Returns the provider-readable location the artifact was resolved from.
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

/// One extension in the static closure a provider compiled into a runtime.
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
    /// Records an extension compiled from the PHP source tree.
    ///
    /// `version` is the version the caller assigns, or `None`. The Static PHP
    /// CLI reader in `ripht-build` assigns the PHP version to every package the
    /// provider output gives no artifact, inferring from that missing artifact
    /// that the package is compiled from the PHP source tree; the inference is
    /// unconfirmed for `igbinary` and other PECL packages. Sources are sorted and
    /// de-duplicated.
    pub fn builtin(
        name: PhpExtensionName,
        sources: impl IntoIterator<Item = ExtensionSource>,
        version: Option<String>,
    ) -> Result<Self, RuntimeProfileError> {
        Self::checked(name, sources, ExtensionOrigin::Builtin, version, None)
    }

    /// Records an extension compiled from its own provider artifact.
    ///
    /// Sources are sorted and de-duplicated.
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

    /// Returns the sorted sources that caused this extension to be built.
    pub fn sources(&self) -> &[ExtensionSource] {
        &self.sources
    }

    /// Returns whether the extension is bundled with PHP or supplied separately.
    pub fn origin(&self) -> ExtensionOrigin {
        self.origin
    }

    /// Returns the version stored for the extension, when there is one.
    ///
    /// For a built-in extension this is a version the builder assigned, not one
    /// the extension reported; for a third-party extension it is the version the
    /// provider's download cache recorded for its artifact.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Returns the artifact that supplies a third-party extension.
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

/// The static extension closure a provider compiled into one runtime.
///
/// Sorted by canonical name with no duplicates, so equal closures serialize to
/// equal bytes.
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
    /// Sorts records by name and refuses a name that appears twice.
    pub fn new(
        extensions: impl IntoIterator<Item = BuiltExtension>,
    ) -> Result<Self, RuntimeProfileError> {
        let mut extensions = extensions.into_iter().collect::<Vec<_>>();

        extensions.sort_by(|left, right| left.name.cmp(&right.name));

        let extensions = Self(extensions);

        extensions.validate()?;

        Ok(extensions)
    }

    /// Returns the number of extensions.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether the closure is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the records in canonical order.
    pub fn as_slice(&self) -> &[BuiltExtension] {
        &self.0
    }

    /// Returns an iterator over the records in canonical order.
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
