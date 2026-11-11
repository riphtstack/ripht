//! Immutable provider and artifact selections for one runtime build.

use std::error::Error;

use ripht_runtime_manifest::{
    BuiltExtensions, ExtensionSource, LicenseManifestError, ProviderPin, RuntimeProfileMetadata,
    RuntimeSapi, RuntimeTargetTriple,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::Digest;
use thiserror::Error;

use crate::recipe::SchemaJsonObject;
use crate::{PackageSourcePolicy, RuntimeRecipe, RuntimeRecipeJsonError};

/// Schema version for [`RuntimeBuildLock`].
pub const RESOLVED_BUILD_LOCK_SCHEMA_VERSION: u32 = 4;

/// How one provider artifact was resolved.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedArtifactKind {
    /// Bytes are built from a source archive.
    Source,
    /// Bytes are consumed from a provider binary package.
    Binary,
}

/// Filesystem representation selected by the provider for one artifact.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedArtifactRepresentation {
    /// One immutable regular file.
    File,
    /// One immutable directory tree with a deterministic replay archive.
    Directory,
}

/// One immutable artifact selection made before provider execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ResolvedArtifact {
    name: String,
    kind: ResolvedArtifactKind,
    representation: ResolvedArtifactRepresentation,
    location: String,
    sha256: String,
    replay_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolvedArtifactWire {
    name: String,
    kind: ResolvedArtifactKind,
    representation: ResolvedArtifactRepresentation,
    location: String,
    sha256: String,
    replay_sha256: Option<String>,
}

impl<'de> Deserialize<'de> for ResolvedArtifact {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ResolvedArtifactWire::deserialize(deserializer)?;
        Self::new_with_representation(
            wire.name,
            wire.kind,
            wire.representation,
            wire.location,
            wire.sha256,
            wire.replay_sha256,
        )
        .map_err(de::Error::custom)
    }
}

impl ResolvedArtifact {
    /// Creates one digest-pinned regular-file artifact selection.
    pub fn new(
        name: impl Into<String>,
        kind: ResolvedArtifactKind,
        location: impl Into<String>,
        sha256: impl Into<String>,
    ) -> Result<Self, RuntimeBuildLockError> {
        Self::new_with_representation(
            name,
            kind,
            ResolvedArtifactRepresentation::File,
            location,
            sha256,
            None,
        )
    }

    /// Creates one digest-pinned directory artifact with its replay archive identity.
    pub fn new_directory(
        name: impl Into<String>,
        kind: ResolvedArtifactKind,
        location: impl Into<String>,
        sha256: impl Into<String>,
        replay_sha256: impl Into<String>,
    ) -> Result<Self, RuntimeBuildLockError> {
        Self::new_with_representation(
            name,
            kind,
            ResolvedArtifactRepresentation::Directory,
            location,
            sha256,
            Some(replay_sha256.into()),
        )
    }

    fn new_with_representation(
        name: impl Into<String>,
        kind: ResolvedArtifactKind,
        representation: ResolvedArtifactRepresentation,
        location: impl Into<String>,
        sha256: impl Into<String>,
        replay_sha256: Option<String>,
    ) -> Result<Self, RuntimeBuildLockError> {
        let artifact = Self {
            name: name.into(),
            kind,
            representation,
            location: location.into(),
            sha256: sha256.into(),
            replay_sha256,
        };
        artifact.validate()?;
        Ok(artifact)
    }

    /// Returns the canonical provider artifact name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether source or binary bytes were selected.
    pub fn kind(&self) -> ResolvedArtifactKind {
        self.kind
    }

    /// Returns whether the provider selected a file or directory tree.
    pub fn representation(&self) -> ResolvedArtifactRepresentation {
        self.representation
    }

    /// Returns the exact provider-readable location.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Returns the lowercase SHA-256 digest of the file or canonical directory tree.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Returns the deterministic replay-archive digest for a directory artifact.
    pub fn replay_sha256(&self) -> Option<&str> {
        self.replay_sha256.as_deref()
    }

    fn validate(&self) -> Result<(), RuntimeBuildLockError> {
        validate_name(&self.name)?;
        validate_location(&self.location)?;
        validate_sha256("artifacts[].sha256", &self.sha256)?;
        match (self.representation, &self.replay_sha256) {
            (ResolvedArtifactRepresentation::File, None) => Ok(()),
            (ResolvedArtifactRepresentation::Directory, Some(digest)) => {
                validate_sha256("artifacts[].replay_sha256", digest)
            }
            (ResolvedArtifactRepresentation::File, Some(_)) => {
                Err(RuntimeBuildLockError::UnexpectedReplayDigest {
                    name: self.name.clone(),
                })
            }
            (ResolvedArtifactRepresentation::Directory, None) => {
                Err(RuntimeBuildLockError::MissingReplayDigest {
                    name: self.name.clone(),
                })
            }
        }
    }
}

/// Exact provider and artifact selections for one canonical recipe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeBuildLock {
    schema_version: u32,
    recipe_sha256: String,
    provider: ProviderPin,
    resolved_extensions: BuiltExtensions,
    artifacts: Vec<ResolvedArtifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeBuildLockWire {
    schema_version: u32,
    recipe_sha256: String,
    provider: ProviderPin,
    resolved_extensions: BuiltExtensions,
    artifacts: Vec<ResolvedArtifact>,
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
struct ResolvedArtifactJsonWire {
    name: String,
    kind: ResolvedArtifactKind,
    representation: ResolvedArtifactRepresentation,
    location: String,
    sha256: String,
    replay_sha256: Option<String>,
}

impl<'de> Deserialize<'de> for RuntimeBuildLock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeBuildLockWire::deserialize(deserializer)?;
        Self::from_wire(wire).map_err(de::Error::custom)
    }
}

impl RuntimeBuildLock {
    /// Creates a lock with an empty static extension closure and orders
    /// resolved artifacts by canonical name.
    ///
    /// A recipe that requests any PHP extension needs the provider's closure
    /// and is locked through [`Self::new_with_resolved_extensions`].
    pub fn new(
        recipe: &RuntimeRecipe,
        provider: ProviderPin,
        artifacts: Vec<ResolvedArtifact>,
    ) -> Result<Self, RuntimeBuildLockCreateError> {
        Self::new_with_resolved_extensions(recipe, provider, BuiltExtensions::default(), artifacts)
    }

    /// Creates a lock with the provider's exact static extension closure.
    pub fn new_with_resolved_extensions(
        recipe: &RuntimeRecipe,
        provider: ProviderPin,
        resolved_extensions: BuiltExtensions,
        mut artifacts: Vec<ResolvedArtifact>,
    ) -> Result<Self, RuntimeBuildLockCreateError> {
        let recipe_sha256 = recipe
            .sha256()
            .map_err(RuntimeBuildLockCreateError::Recipe)?;
        artifacts.sort_by(|left, right| left.name.cmp(&right.name));
        let build_lock = Self {
            schema_version: RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
            recipe_sha256,
            provider,
            resolved_extensions,
            artifacts,
        };
        build_lock
            .validate()
            .map_err(RuntimeBuildLockCreateError::Lock)?;
        build_lock
            .validate_resolution(recipe)
            .map_err(RuntimeBuildLockCreateError::Lock)?;
        Ok(build_lock)
    }

    /// Validates schema, identities, ordering, and artifact completeness.
    pub fn validate(&self) -> Result<(), RuntimeBuildLockError> {
        if self.schema_version != RESOLVED_BUILD_LOCK_SCHEMA_VERSION {
            return Err(RuntimeBuildLockError::UnsupportedSchemaVersion {
                expected: RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_sha256("recipe_sha256", &self.recipe_sha256)?;
        if self.artifacts.is_empty() {
            return Err(RuntimeBuildLockError::EmptyArtifacts);
        }
        for artifact in &self.artifacts {
            artifact.validate()?;
        }
        for pair in self.artifacts.windows(2) {
            if pair[0].name == pair[1].name {
                return Err(RuntimeBuildLockError::DuplicateArtifact {
                    name: pair[0].name.clone(),
                });
            }
            if pair[0].name > pair[1].name {
                return Err(RuntimeBuildLockError::ArtifactsNotSorted);
            }
        }
        for extension in &self.resolved_extensions {
            if let Some(reference) = extension.artifact()
                && !self.artifacts.iter().any(|artifact| {
                    artifact.sha256 == reference.sha256()
                        && artifact.location == reference.location()
                })
            {
                return Err(RuntimeBuildLockError::ExtensionArtifactNotLocked {
                    extension: extension.name().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Verifies that this lock belongs to the supplied recipe.
    pub fn validate_recipe(
        &self,
        recipe: &RuntimeRecipe,
    ) -> Result<(), RuntimeBuildLockRecipeError> {
        let found = recipe
            .sha256()
            .map_err(RuntimeBuildLockRecipeError::Recipe)?;
        if found != self.recipe_sha256 {
            return Err(RuntimeBuildLockRecipeError::DigestMismatch {
                expected: self.recipe_sha256.clone(),
                found,
            });
        }
        self.validate_resolution(recipe)
            .map_err(RuntimeBuildLockRecipeError::Resolution)?;
        Ok(())
    }

    /// Returns the SHA-256 identity of the canonical build-lock JSON.
    pub fn sha256(&self) -> Result<String, RuntimeBuildLockJsonError> {
        let json = self.to_json()?;
        Ok(format!("{:x}", sha2::Sha256::digest(json.as_bytes())))
    }

    /// Verifies that a runtime profile was emitted from this resolved lock.
    pub fn validate_runtime_profile(
        &self,
        recipe: &RuntimeRecipe,
        profile: &RuntimeProfileMetadata,
    ) -> Result<(), RuntimeBuildLockProfileError> {
        self.validate_recipe(recipe)
            .map_err(RuntimeBuildLockProfileError::Recipe)?;
        let build_lock_sha256 = self.sha256().map_err(RuntimeBuildLockProfileError::Lock)?;
        if profile.build_lock_sha256() != build_lock_sha256 {
            return Err(RuntimeBuildLockProfileError::DigestMismatch {
                expected: build_lock_sha256,
                found: profile.build_lock_sha256().to_string(),
            });
        }
        if profile.target() != recipe.target() {
            return Err(RuntimeBuildLockProfileError::TargetMismatch);
        }
        if profile.php_version() != recipe.php_version() {
            return Err(RuntimeBuildLockProfileError::PhpVersionMismatch);
        }
        if profile.thread_model() != recipe.thread_model() {
            return Err(RuntimeBuildLockProfileError::ThreadModelMismatch);
        }
        if profile.extensions() != &self.resolved_extensions {
            return Err(RuntimeBuildLockProfileError::ExtensionsMismatch);
        }
        if profile.sapi() == RuntimeSapi::Embed
            && !recipe.sapis().contains(&crate::BuildSapi::Embed)
        {
            return Err(RuntimeBuildLockProfileError::SapiMismatch);
        }
        if profile.provenance().provider() != self.provider.provider()
            || profile.provenance().provider_version() != Some(self.provider.version())
        {
            return Err(RuntimeBuildLockProfileError::ProviderMismatch);
        }
        Ok(())
    }

    /// Serializes the validated lock as deterministic pretty JSON.
    pub fn to_json(&self) -> Result<String, RuntimeBuildLockJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(RuntimeBuildLockJsonError::Json)
    }

    /// Parses and validates deterministic build-lock JSON.
    pub fn from_json(input: &str) -> Result<Self, RuntimeBuildLockJsonError> {
        let mut envelope =
            SchemaJsonObject::from_json(input).map_err(RuntimeBuildLockJsonError::Json)?;
        if envelope.schema_version != RESOLVED_BUILD_LOCK_SCHEMA_VERSION {
            return Err(RuntimeBuildLockJsonError::Invalid(
                RuntimeBuildLockError::UnsupportedSchemaVersion {
                    expected: RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
                    found: envelope.schema_version,
                },
            ));
        }
        envelope
            .reject_unknown(&[
                "recipe_sha256",
                "provider",
                "resolved_extensions",
                "artifacts",
            ])
            .map_err(RuntimeBuildLockJsonError::Json)?;
        let recipe_sha256: String =
            parse_required_lock_json(envelope.take("recipe_sha256"), "recipe_sha256")?;
        let provider = required_lock_field(envelope.take("provider"), "provider")?;
        let resolved_extensions =
            required_lock_field(envelope.take("resolved_extensions"), "resolved_extensions")?;
        let artifacts = required_lock_field(envelope.take("artifacts"), "artifacts")?;
        let provider: ProviderPinJsonWire =
            serde_json::from_str(provider.get()).map_err(RuntimeBuildLockJsonError::Json)?;
        let artifacts: Vec<ResolvedArtifactJsonWire> =
            serde_json::from_str(artifacts.get()).map_err(RuntimeBuildLockJsonError::Json)?;
        let resolved_extensions: BuiltExtensions = serde_json::from_str(resolved_extensions.get())
            .map_err(RuntimeBuildLockJsonError::Json)?;
        let wire = RuntimeBuildLockWire {
            schema_version: envelope.schema_version,
            recipe_sha256,
            provider: ProviderPin::new(
                provider.provider,
                provider.version,
                RuntimeTargetTriple::new(provider.execution_target.triple).map_err(|error| {
                    RuntimeBuildLockError::Provider(LicenseManifestError::InvalidTargetTriple {
                        triple: error.triple,
                    })
                })?,
                provider.executable_sha256,
            )
            .map_err(RuntimeBuildLockError::Provider)?,
            resolved_extensions,
            artifacts: artifacts
                .into_iter()
                .map(|artifact| {
                    ResolvedArtifact::new_with_representation(
                        artifact.name,
                        artifact.kind,
                        artifact.representation,
                        artifact.location,
                        artifact.sha256,
                        artifact.replay_sha256,
                    )
                })
                .collect::<Result<_, _>>()?,
        };
        Self::from_wire(wire).map_err(RuntimeBuildLockJsonError::Invalid)
    }

    /// Returns the canonical recipe digest.
    pub fn recipe_sha256(&self) -> &str {
        &self.recipe_sha256
    }

    /// Returns the reviewed provider identity.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns the provider's exact static extension closure.
    pub fn resolved_extensions(&self) -> &BuiltExtensions {
        &self.resolved_extensions
    }

    /// Returns artifact selections in canonical order.
    pub fn artifacts(&self) -> &[ResolvedArtifact] {
        &self.artifacts
    }

    fn from_wire(wire: RuntimeBuildLockWire) -> Result<Self, RuntimeBuildLockError> {
        let build_lock = Self {
            schema_version: wire.schema_version,
            recipe_sha256: wire.recipe_sha256,
            provider: wire.provider,
            resolved_extensions: wire.resolved_extensions,
            artifacts: wire.artifacts,
        };
        build_lock.validate()?;
        Ok(build_lock)
    }

    fn validate_resolution(&self, recipe: &RuntimeRecipe) -> Result<(), RuntimeBuildLockError> {
        for extension in recipe.extensions().iter() {
            if !self
                .resolved_extensions
                .iter()
                .any(|resolved| resolved.name() == extension.name())
            {
                return Err(RuntimeBuildLockError::MissingRecipeExtension {
                    extension: extension.name().to_string(),
                });
            }
        }
        for resolved in &self.resolved_extensions {
            let requested = recipe
                .extensions()
                .iter()
                .find(|extension| extension.name() == resolved.name());
            let expected = requested.map_or(&[ExtensionSource::Dependency][..], |extension| {
                extension.sources()
            });
            if resolved.sources() != expected {
                return Err(RuntimeBuildLockError::ExtensionSourcesMismatch {
                    extension: resolved.name().to_string(),
                });
            }
        }

        if recipe.package_source_policy() == PackageSourcePolicy::SourceOnly
            && let Some(artifact) = self
                .artifacts
                .iter()
                .find(|artifact| artifact.kind == ResolvedArtifactKind::Binary)
        {
            return Err(RuntimeBuildLockError::BinaryForbidden {
                name: artifact.name.clone(),
            });
        }

        for (name, source) in recipe.source_overrides() {
            let artifact = self
                .artifacts
                .iter()
                .find(|artifact| artifact.name == *name)
                .ok_or_else(|| RuntimeBuildLockError::MissingSourceOverride {
                    name: name.clone(),
                })?;
            if artifact.kind != ResolvedArtifactKind::Source {
                return Err(RuntimeBuildLockError::SourceOverrideKind { name: name.clone() });
            }
            if artifact.representation != ResolvedArtifactRepresentation::File {
                return Err(RuntimeBuildLockError::SourceOverrideRepresentation {
                    name: name.clone(),
                });
            }
            if artifact.location != source.location() {
                return Err(RuntimeBuildLockError::SourceOverrideLocation { name: name.clone() });
            }
            if artifact.sha256 != source.sha256() {
                return Err(RuntimeBuildLockError::SourceOverrideDigest { name: name.clone() });
            }
        }

        Ok(())
    }
}

fn required_lock_field<T>(
    value: Option<T>,
    field: &'static str,
) -> Result<T, RuntimeBuildLockJsonError> {
    value.ok_or(RuntimeBuildLockJsonError::Invalid(
        RuntimeBuildLockError::MissingField { field },
    ))
}

fn parse_required_lock_json<T>(
    value: Option<Box<RawValue>>,
    field: &'static str,
) -> Result<T, RuntimeBuildLockJsonError>
where
    T: for<'de> Deserialize<'de>,
{
    let value = required_lock_field(value, field)?;
    serde_json::from_str(value.get()).map_err(RuntimeBuildLockJsonError::Json)
}

fn validate_name(value: &str) -> Result<(), RuntimeBuildLockError> {
    if value.is_empty()
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'+' | b'-' | b'.' | b'_')
        })
    {
        return Err(RuntimeBuildLockError::InvalidArtifactName {
            name: value.to_string(),
        });
    }
    Ok(())
}

fn validate_location(value: &str) -> Result<(), RuntimeBuildLockError> {
    if value.trim() != value || value.is_empty() || value.chars().any(char::is_control) {
        return Err(RuntimeBuildLockError::InvalidArtifactLocation);
    }
    Ok(())
}

fn validate_sha256(field: &'static str, value: &str) -> Result<(), RuntimeBuildLockError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(RuntimeBuildLockError::InvalidSha256 { field });
    }
    Ok(())
}

/// Construction failure for a recipe-bound build lock.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockCreateError {
    /// The canonical recipe identity could not be produced.
    #[error("could not compute runtime recipe identity: {0}")]
    Recipe(#[source] RuntimeRecipeJsonError),
    /// A resolved artifact violates the build-lock contract.
    #[error(transparent)]
    Lock(RuntimeBuildLockError),
}

/// Invalid or noncanonical resolved build-lock data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockError {
    /// A required current-schema field is missing.
    #[error("missing required runtime build-lock field {field}")]
    MissingField {
        /// Missing field name.
        field: &'static str,
    },
    /// The provider pin is invalid.
    #[error(transparent)]
    Provider(#[from] LicenseManifestError),
    /// The lock schema is unsupported.
    #[error("unsupported runtime-build-lock schema version {found}; expected {expected}")]
    UnsupportedSchemaVersion {
        /// Supported schema version.
        expected: u32,
        /// Version found in the lock.
        found: u32,
    },
    /// The recipe or artifact digest is not lowercase SHA-256.
    #[error("{field} must be a lowercase SHA-256 digest")]
    InvalidSha256 {
        /// Field containing the invalid digest.
        field: &'static str,
    },
    /// No artifact selections were recorded.
    #[error("runtime build lock has no resolved artifacts")]
    EmptyArtifacts,
    /// The provider omitted an extension requested by the recipe.
    #[error("resolved static extensions omit recipe extension {extension:?}")]
    MissingRecipeExtension {
        /// Missing canonical extension name.
        extension: String,
    },
    /// A resolved extension's sources disagree with the recipe: a requested
    /// extension keeps its requested sources and every other extension is a
    /// dependency.
    #[error("resolved extension {extension:?} records sources that disagree with the recipe")]
    ExtensionSourcesMismatch {
        /// Extension whose sources disagree.
        extension: String,
    },
    /// A third-party extension names an artifact the lock does not contain.
    #[error("resolved extension {extension:?} names an artifact absent from the build lock")]
    ExtensionArtifactNotLocked {
        /// Extension whose artifact is not locked.
        extension: String,
    },
    /// An artifact name is not canonical.
    #[error("invalid resolved artifact name {name:?}")]
    InvalidArtifactName {
        /// Rejected artifact name.
        name: String,
    },
    /// An artifact location is empty, noncanonical, or contains control characters.
    #[error(
        "resolved artifact location must be nonempty and contain no surrounding whitespace or control characters"
    )]
    InvalidArtifactLocation,
    /// A file artifact unexpectedly declares a replay archive digest.
    #[error("file artifact {name:?} must not declare a replay archive digest")]
    UnexpectedReplayDigest {
        /// Invalid artifact name.
        name: String,
    },
    /// A directory artifact omits its deterministic replay archive digest.
    #[error("directory artifact {name:?} must declare a replay archive digest")]
    MissingReplayDigest {
        /// Invalid artifact name.
        name: String,
    },
    /// One artifact name appears more than once.
    #[error("duplicate resolved artifact {name:?}")]
    DuplicateArtifact {
        /// Duplicated artifact name.
        name: String,
    },
    /// Serialized artifacts are not in canonical order.
    #[error("resolved artifacts must be sorted by name")]
    ArtifactsNotSorted,
    /// Source-only resolution selected a binary artifact.
    #[error("source-only recipe resolved binary artifact {name:?}")]
    BinaryForbidden {
        /// Binary artifact selected in violation of policy.
        name: String,
    },
    /// A recipe source override has no resolved artifact.
    #[error("source override {name:?} is absent from the resolved build lock")]
    MissingSourceOverride {
        /// Missing artifact name.
        name: String,
    },
    /// A recipe source override resolved as a binary artifact.
    #[error("source override {name:?} did not resolve from source")]
    SourceOverrideKind {
        /// Mismatched artifact name.
        name: String,
    },
    /// A recipe source override resolved as a directory instead of its supplied archive.
    #[error("source override {name:?} did not resolve as a regular file")]
    SourceOverrideRepresentation {
        /// Mismatched artifact name.
        name: String,
    },
    /// A recipe source override resolved from another location.
    #[error("source override {name:?} resolved from another location")]
    SourceOverrideLocation {
        /// Mismatched artifact name.
        name: String,
    },
    /// A recipe source override resolved to other bytes.
    #[error("source override {name:?} resolved to another digest")]
    SourceOverrideDigest {
        /// Mismatched artifact name.
        name: String,
    },
}

/// Serialization or validation failure for build-lock JSON.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockJsonError {
    /// JSON could not be encoded or decoded.
    #[error("invalid runtime-build-lock JSON: {0}")]
    Json(#[source] serde_json::Error),
    /// Decoded JSON violates the build-lock contract.
    #[error(transparent)]
    Invalid(#[from] RuntimeBuildLockError),
}

/// Failure to bind a resolved lock to the recipe supplied for execution.
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeBuildLockRecipeError {
    /// The canonical recipe identity could not be produced.
    Recipe(RuntimeRecipeJsonError),
    /// The lock belongs to another recipe.
    DigestMismatch {
        /// Recipe digest recorded by the lock.
        expected: String,
        /// Digest computed from the supplied recipe.
        found: String,
    },
    /// The resolved artifacts violate the recipe's source policy or overrides.
    Resolution(RuntimeBuildLockError),
}

impl std::fmt::Display for RuntimeBuildLockRecipeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recipe(error) => write!(
                formatter,
                "could not compute runtime recipe identity: {error}"
            ),
            Self::DigestMismatch { expected, found } => write!(
                formatter,
                "runtime build lock belongs to recipe {expected}, not {found}"
            ),
            Self::Resolution(error) => error.fmt(formatter),
        }
    }
}

impl Error for RuntimeBuildLockRecipeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Recipe(error) => Some(error),
            Self::Resolution(error) => Some(error),
            Self::DigestMismatch { .. } => None,
        }
    }
}

/// Failure to bind emitted runtime metadata to its recipe and resolved lock.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockProfileError {
    /// The lock does not belong to the supplied recipe.
    #[error("runtime build lock does not match its recipe: {0}")]
    Recipe(#[source] RuntimeBuildLockRecipeError),
    /// The canonical lock identity could not be produced.
    #[error("could not compute runtime build-lock identity: {0}")]
    Lock(#[source] RuntimeBuildLockJsonError),
    /// The profile records another build-lock digest.
    #[error("runtime profile records build lock {found}; expected {expected}")]
    DigestMismatch {
        /// Digest of this build lock.
        expected: String,
        /// Digest recorded by the profile.
        found: String,
    },
    /// The emitted runtime target differs from the recipe target.
    #[error("runtime profile target does not match the runtime recipe")]
    TargetMismatch,
    /// The emitted provider name or version differs from the provider pin.
    #[error("runtime profile provider does not match the resolved provider pin")]
    ProviderMismatch,
    /// The emitted PHP version differs from the recipe.
    #[error("runtime profile PHP version does not match the runtime recipe")]
    PhpVersionMismatch,
    /// The emitted thread model differs from the recipe.
    #[error("runtime profile thread model does not match the runtime recipe")]
    ThreadModelMismatch,
    /// The emitted extension set differs from the provider's resolved closure.
    #[error("runtime profile extensions do not match the resolved build lock")]
    ExtensionsMismatch,
    /// The emitted SAPI was not requested by the recipe.
    #[error("runtime profile SAPI does not match the runtime recipe")]
    SapiMismatch,
}
