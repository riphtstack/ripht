//! Lockfile recording the exact inputs resolved for one static PHP build.
//!
//! Much like `composer.lock` pins every package resolved from `composer.json`,
//! [`RuntimeBuildLock`] pins everything resolved from a [`RuntimeRecipe`]: the
//! recipe hash, the exact `static-php-cli` build tool identity, the full set of
//! compiled static PHP extensions (including transitive dependencies), and
//! every source archive or binary package with its SHA-256 digest.

use std::error::Error;

use ripht_runtime_manifest::{
    BuiltExtensions, ExtensionSource, LicenseManifestError, ProviderPin, RuntimeProfile,
    RuntimeSapi, RuntimeTargetTriple, is_sha256,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::Digest;
use thiserror::Error;

use crate::recipe::SchemaJsonObject;
use crate::{PackageSourcePolicy, RuntimeRecipe, RuntimeRecipeJsonError};

/// Schema version written into serialized [`RuntimeBuildLock`] JSON.
pub const RUNTIME_BUILD_LOCK_SCHEMA_VERSION: u32 = 5;

/// Whether a resolved build artifact came from source code or a prebuilt binary.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedArtifactKind {
    /// Compiled from a downloaded source archive or source checkout.
    Source,
    /// Reused from a prebuilt binary package.
    Binary,
    /// Used by static-php-cli while building the runtime.
    Tool,
}

/// Whether a resolved artifact on disk is a single file or a directory tree.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResolvedArtifactRepresentation {
    /// One regular file (such as a `.tar.xz` or `.tgz` archive).
    File,
    /// A directory tree (such as a Git checkout), paired with a deterministic
    /// tar replay digest.
    Directory,
}

/// One SHA-256-pinned source or binary artifact recorded in a [`RuntimeBuildLock`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ResolvedArtifact {
    name: String,
    kind: ResolvedArtifactKind,
    representation: ResolvedArtifactRepresentation,
    location: String,
    sha256: String,
    replay_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_commit: Option<String>,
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
    source_commit: Option<String>,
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
            wire.source_commit,
        )
        .map_err(de::Error::custom)
    }
}

impl ResolvedArtifact {
    /// Creates a file-backed artifact pinned to a lowercase SHA-256 digest.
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
            None,
        )
    }

    /// Creates a directory-backed artifact pinned to both its tree digest and
    /// its deterministic replay archive digest.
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
            None,
        )
    }

    fn new_with_representation(
        name: impl Into<String>,
        kind: ResolvedArtifactKind,
        representation: ResolvedArtifactRepresentation,
        location: impl Into<String>,
        sha256: impl Into<String>,
        replay_sha256: Option<String>,
        source_commit: Option<String>,
    ) -> Result<Self, RuntimeBuildLockError> {
        let artifact = Self {
            name: name.into(),
            kind,
            representation,
            location: location.into(),
            sha256: sha256.into(),
            replay_sha256,
            source_commit,
        };
        artifact.validate()?;
        Ok(artifact)
    }

    /// Returns the artifact's canonical name (for example `"php-src"` or `"curl"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether this artifact was built from source or taken from a binary package.
    pub fn kind(&self) -> ResolvedArtifactKind {
        self.kind
    }

    /// Returns the URL or provider reference the artifact came from.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Returns the lowercase SHA-256 digest of the file or directory tree.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// The Git commit static-php-cli recorded for a cloned source.
    pub fn source_commit(&self) -> Option<&str> {
        self.source_commit.as_deref()
    }

    pub(crate) fn with_source_commit(
        mut self,
        commit: &str,
    ) -> Result<Self, RuntimeBuildLockError> {
        self.source_commit = Some(commit.to_owned());
        self.validate()?;
        Ok(self)
    }

    fn validate(&self) -> Result<(), RuntimeBuildLockError> {
        if let Some(commit) = &self.source_commit
            && (self.representation != ResolvedArtifactRepresentation::Directory
                || commit.len() != 40
                || !commit
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        {
            return Err(RuntimeBuildLockError::InvalidSourceCommit {
                name: self.name.clone(),
            });
        }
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

/// Resolved lockfile for one [`RuntimeRecipe`] build.
///
/// Records the SHA-256 of the recipe, the exact build tool (`ProviderPin`), the
/// full set of compiled static PHP extensions (`BuiltExtensions`), and every
/// downloaded source or binary [`ResolvedArtifact`] sorted by name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeBuildLock {
    schema_version: u32,
    recipe_sha256: String,
    provider: ProviderPin,
    built_extensions: BuiltExtensions,
    artifacts: Vec<ResolvedArtifact>,
}

// The field name is part of the digest stored in the runtime profile and link plan.
fn extensions_field(schema: u32) -> &'static str {
    if schema == 4 {
        "resolved_extensions"
    } else {
        "built_extensions"
    }
}

impl Serialize for RuntimeBuildLock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("RuntimeBuildLock", 5)?;
        state.serialize_field("schema_version", &self.schema_version)?;
        state.serialize_field("recipe_sha256", &self.recipe_sha256)?;
        state.serialize_field("provider", &self.provider)?;
        state.serialize_field(
            extensions_field(self.schema_version),
            &self.built_extensions,
        )?;
        state.serialize_field("artifacts", &self.artifacts)?;
        state.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeBuildLockWire {
    schema_version: u32,
    recipe_sha256: String,
    provider: ProviderPin,
    built_extensions: BuiltExtensions,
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
    source_commit: Option<String>,
}

impl<'de> Deserialize<'de> for RuntimeBuildLock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeBuildLockWire::deserialize(deserializer)?;
        if wire.schema_version != RUNTIME_BUILD_LOCK_SCHEMA_VERSION {
            return Err(de::Error::custom(
                RuntimeBuildLockError::UnsupportedSchemaVersion {
                    expected: RUNTIME_BUILD_LOCK_SCHEMA_VERSION,
                    found: wire.schema_version,
                },
            ));
        }
        Self::from_wire(wire).map_err(de::Error::custom)
    }
}

impl RuntimeBuildLock {
    /// Creates a build lock recording the full set of compiled static PHP
    /// extensions and sorting `artifacts` by name.
    pub fn new(
        recipe: &RuntimeRecipe,
        provider: ProviderPin,
        built_extensions: BuiltExtensions,
        mut artifacts: Vec<ResolvedArtifact>,
    ) -> Result<Self, RuntimeBuildLockCreateError> {
        let recipe_sha256 = recipe
            .sha256()
            .map_err(RuntimeBuildLockCreateError::Recipe)?;
        artifacts.sort_by(|left, right| left.name.cmp(&right.name));
        let build_lock = Self {
            schema_version: RUNTIME_BUILD_LOCK_SCHEMA_VERSION,
            recipe_sha256,
            provider,
            built_extensions,
            artifacts,
        };
        build_lock
            .ensure_valid()
            .map_err(RuntimeBuildLockCreateError::Lock)?;
        build_lock
            .validate_resolution(recipe)
            .map_err(RuntimeBuildLockCreateError::Lock)?;
        Ok(build_lock)
    }

    /// Checks schema version, SHA-256 digests, sorted unique artifacts, and
    /// that every third-party extension's artifact appears in this lock.
    pub fn ensure_valid(&self) -> Result<(), RuntimeBuildLockError> {
        if self.schema_version != RUNTIME_BUILD_LOCK_SCHEMA_VERSION
            && (self.schema_version != 4
                || self.artifacts.iter().any(|artifact| {
                    artifact.kind == ResolvedArtifactKind::Tool || artifact.source_commit.is_some()
                }))
        {
            return Err(RuntimeBuildLockError::UnsupportedSchemaVersion {
                expected: RUNTIME_BUILD_LOCK_SCHEMA_VERSION,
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
        for extension in &self.built_extensions {
            if let Some(reference) = extension.artifact()
                && !self.runtime_artifacts().any(|artifact| {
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

    /// Checks that this lock matches `recipe`'s SHA-256, requested extensions,
    /// source policy, and source overrides.
    pub fn ensure_recipe(&self, recipe: &RuntimeRecipe) -> Result<(), RuntimeBuildLockRecipeError> {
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

    /// Returns the lowercase SHA-256 hash of [`Self::to_json`].
    pub fn sha256(&self) -> Result<String, RuntimeBuildLockJsonError> {
        let json = self.to_json()?;
        Ok(format!("{:x}", sha2::Sha256::digest(json.as_bytes())))
    }

    /// Checks that a runtime profile (`ripht-runtime.json`) matches this lock
    /// and `recipe`.
    pub fn ensure_runtime_profile(
        &self,
        recipe: &RuntimeRecipe,
        profile: &RuntimeProfile,
    ) -> Result<(), RuntimeBuildLockProfileError> {
        self.ensure_recipe(recipe)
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
        if profile.extensions() != &self.built_extensions {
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

    /// Serializes this validated lock to deterministic pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, RuntimeBuildLockJsonError> {
        self.ensure_valid()?;
        serde_json::to_string_pretty(self).map_err(RuntimeBuildLockJsonError::Json)
    }

    /// Parses build-lock JSON and rejects unknown fields, wrong schema versions,
    /// or unsorted artifacts.
    pub fn from_json(input: &str) -> Result<Self, RuntimeBuildLockJsonError> {
        Self::parse_json(input, false)
    }

    /// Reads a lock from an installed build, including schema 4 stores awaiting
    /// verification, transaction recovery or cleanup.
    pub fn from_installed_json(input: &str) -> Result<Self, RuntimeBuildLockJsonError> {
        Self::parse_json(input, true)
    }

    fn parse_json(input: &str, installed: bool) -> Result<Self, RuntimeBuildLockJsonError> {
        let mut envelope =
            SchemaJsonObject::from_json(input).map_err(RuntimeBuildLockJsonError::Json)?;
        if envelope.schema_version != RUNTIME_BUILD_LOCK_SCHEMA_VERSION
            && !(installed && envelope.schema_version == 4)
        {
            return Err(RuntimeBuildLockJsonError::Invalid(
                RuntimeBuildLockError::UnsupportedSchemaVersion {
                    expected: RUNTIME_BUILD_LOCK_SCHEMA_VERSION,
                    found: envelope.schema_version,
                },
            ));
        }
        let field = extensions_field(envelope.schema_version);
        envelope
            .reject_unknown(&["recipe_sha256", "provider", field, "artifacts"])
            .map_err(RuntimeBuildLockJsonError::Json)?;
        let recipe_sha256: String =
            parse_required_lock_json(envelope.take("recipe_sha256"), "recipe_sha256")?;
        let provider = required_lock_field(envelope.take("provider"), "provider")?;
        let built_extensions = required_lock_field(envelope.take(field), field)?;
        let artifacts = required_lock_field(envelope.take("artifacts"), "artifacts")?;
        let provider: ProviderPinJsonWire =
            serde_json::from_str(provider.get()).map_err(RuntimeBuildLockJsonError::Json)?;
        let artifacts: Vec<ResolvedArtifactJsonWire> =
            serde_json::from_str(artifacts.get()).map_err(RuntimeBuildLockJsonError::Json)?;
        let built_extensions: BuiltExtensions = serde_json::from_str(built_extensions.get())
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
            built_extensions,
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
                        artifact.source_commit,
                    )
                })
                .collect::<Result<_, _>>()?,
        };
        Self::from_wire(wire).map_err(RuntimeBuildLockJsonError::Invalid)
    }

    /// Returns the SHA-256 digest of the [`RuntimeRecipe`] this lock was built from.
    pub fn recipe_sha256(&self) -> &str {
        &self.recipe_sha256
    }

    /// Returns the pinned build tool identity used for this build.
    pub fn provider(&self) -> &ProviderPin {
        &self.provider
    }

    /// Returns all static PHP extensions compiled into the build, including
    /// transitive extension dependencies.
    pub fn built_extensions(&self) -> &BuiltExtensions {
        &self.built_extensions
    }

    pub(crate) fn runtime_artifacts(&self) -> impl Iterator<Item = &ResolvedArtifact> {
        self.artifacts
            .iter()
            .filter(|artifact| artifact.kind != ResolvedArtifactKind::Tool)
    }

    /// Returns the resolved sources, binaries and tools in sorted name order.
    pub fn artifacts(&self) -> &[ResolvedArtifact] {
        &self.artifacts
    }

    fn from_wire(wire: RuntimeBuildLockWire) -> Result<Self, RuntimeBuildLockError> {
        let build_lock = Self {
            schema_version: wire.schema_version,
            recipe_sha256: wire.recipe_sha256,
            provider: wire.provider,
            built_extensions: wire.built_extensions,
            artifacts: wire.artifacts,
        };
        build_lock.ensure_valid()?;
        Ok(build_lock)
    }

    fn validate_resolution(&self, recipe: &RuntimeRecipe) -> Result<(), RuntimeBuildLockError> {
        for extension in recipe.extensions().iter() {
            if !self
                .built_extensions
                .iter()
                .any(|resolved| resolved.name() == extension.name())
            {
                return Err(RuntimeBuildLockError::MissingRecipeExtension {
                    extension: extension.name().to_string(),
                });
            }
        }
        for resolved in &self.built_extensions {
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
    if !is_sha256(value) {
        return Err(RuntimeBuildLockError::InvalidSha256 { field });
    }
    Ok(())
}

/// Errors returned when creating a [`RuntimeBuildLock`] for a recipe.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockCreateError {
    /// The recipe could not be hashed.
    #[error("could not compute runtime recipe identity: {0}")]
    Recipe(RuntimeRecipeJsonError),
    /// The lock data or artifacts failed validation.
    #[error(transparent)]
    Lock(RuntimeBuildLockError),
}

/// Errors returned when validating [`RuntimeBuildLock`] or [`ResolvedArtifact`] data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockError {
    /// A required field is missing from the lock JSON.
    #[error("missing required runtime build-lock field {field}")]
    MissingField {
        /// Name of the missing field.
        field: &'static str,
    },
    /// The build-tool pin failed validation.
    #[error(transparent)]
    Provider(#[from] LicenseManifestError),
    /// The lock JSON uses an unsupported schema version.
    #[error("unsupported runtime-build-lock schema version {found}; expected {expected}")]
    UnsupportedSchemaVersion {
        /// Schema version this crate supports.
        expected: u32,
        /// Schema version found in the lock.
        found: u32,
    },
    /// A SHA-256 field is not 64 lowercase hexadecimal characters.
    #[error("{field} must be a lowercase SHA-256 digest")]
    InvalidSha256 {
        /// Field containing the rejected digest.
        field: &'static str,
    },
    /// The lock recorded no artifacts.
    #[error("runtime build lock has no resolved artifacts")]
    EmptyArtifacts,
    /// A PHP extension requested by the recipe is missing from the compiled set.
    #[error("resolved static extensions omit recipe extension {extension:?}")]
    MissingRecipeExtension {
        /// Missing canonical extension name.
        extension: String,
    },
    /// A resolved extension's recorded sources do not match the recipe (requested
    /// extensions keep their recipe sources; added dependencies use `Dependency`).
    #[error("resolved extension {extension:?} records sources that disagree with the recipe")]
    ExtensionSourcesMismatch {
        /// Extension whose recorded sources disagree with the recipe.
        extension: String,
    },
    /// A third-party extension references an artifact that is not listed in the lock.
    #[error("resolved extension {extension:?} names an artifact absent from the build lock")]
    ExtensionArtifactNotLocked {
        /// Extension whose artifact is missing from the lock.
        extension: String,
    },
    /// A Git source needs a directory and a full lowercase commit ID.
    #[error("invalid source commit for {name:?}")]
    InvalidSourceCommit {
        /// The artifact carrying the commit.
        name: String,
    },
    /// An artifact name contains invalid characters.
    #[error("invalid resolved artifact name {name:?}")]
    InvalidArtifactName {
        /// Rejected artifact name.
        name: String,
    },
    /// An artifact location is empty, has leading/trailing whitespace, or
    /// contains control characters.
    #[error(
        "resolved artifact location must be nonempty and contain no surrounding whitespace or control characters"
    )]
    InvalidArtifactLocation,
    /// A single-file artifact unexpectedly included a directory replay digest.
    #[error("file artifact {name:?} must not declare a replay archive digest")]
    UnexpectedReplayDigest {
        /// Name of the file artifact.
        name: String,
    },
    /// A directory artifact omitted its deterministic tar replay digest.
    #[error("directory artifact {name:?} must declare a replay archive digest")]
    MissingReplayDigest {
        /// Name of the directory artifact.
        name: String,
    },
    /// Two artifacts in the lock share the same name.
    #[error("duplicate resolved artifact {name:?}")]
    DuplicateArtifact {
        /// Duplicated artifact name.
        name: String,
    },
    /// The artifact list is not sorted by name.
    #[error("resolved artifacts must be sorted by name")]
    ArtifactsNotSorted,
    /// A `SourceOnly` recipe resolved a prebuilt binary artifact.
    #[error("source-only recipe resolved binary artifact {name:?}")]
    BinaryForbidden {
        /// Name of the binary artifact.
        name: String,
    },
    /// A source override declared in the recipe is missing from the lock.
    #[error("source override {name:?} is absent from the resolved build lock")]
    MissingSourceOverride {
        /// Name of the missing override artifact.
        name: String,
    },
    /// A recipe source override resolved as a binary instead of source.
    #[error("source override {name:?} did not resolve from source")]
    SourceOverrideKind {
        /// Name of the mismatched artifact.
        name: String,
    },
    /// A recipe source override resolved as a directory instead of a regular archive file.
    #[error("source override {name:?} did not resolve as a regular file")]
    SourceOverrideRepresentation {
        /// Name of the mismatched artifact.
        name: String,
    },
    /// A recipe source override resolved from a different URL or path than requested.
    #[error("source override {name:?} resolved from another location")]
    SourceOverrideLocation {
        /// Name of the mismatched artifact.
        name: String,
    },
    /// A recipe source override resolved to a different SHA-256 digest than requested.
    #[error("source override {name:?} resolved to another digest")]
    SourceOverrideDigest {
        /// Name of the mismatched artifact.
        name: String,
    },
}

/// Errors returned when encoding or decoding [`RuntimeBuildLock`] JSON.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockJsonError {
    /// The input could not be parsed or serialized as JSON.
    #[error("invalid runtime-build-lock JSON: {0}")]
    Json(serde_json::Error),
    /// The JSON decoded, but its values failed build-lock validation.
    #[error(transparent)]
    Invalid(#[from] RuntimeBuildLockError),
}

/// Errors returned when checking a [`RuntimeBuildLock`] against a [`RuntimeRecipe`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeBuildLockRecipeError {
    /// The recipe could not be hashed.
    Recipe(RuntimeRecipeJsonError),
    /// The lock's `recipe_sha256` does not match the supplied recipe.
    DigestMismatch {
        /// Recipe digest recorded in the lock.
        expected: String,
        /// Digest computed from the supplied recipe.
        found: String,
    },
    /// The lock's extensions, source policy, or source overrides disagree with the recipe.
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
            Self::Recipe(error) => error.source(),
            Self::Resolution(error) => error.source(),
            Self::DigestMismatch { .. } => None,
        }
    }
}

/// Errors returned when checking a `RuntimeProfile` against a
/// [`RuntimeRecipe`] and [`RuntimeBuildLock`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeBuildLockProfileError {
    /// The lock does not match the supplied recipe.
    #[error("runtime build lock does not match its recipe: {0}")]
    Recipe(RuntimeBuildLockRecipeError),
    /// The build lock could not be hashed.
    #[error("could not compute runtime build-lock identity: {0}")]
    Lock(RuntimeBuildLockJsonError),
    /// The runtime profile records a different `build_lock_sha256`.
    #[error("runtime profile records build lock {found}; expected {expected}")]
    DigestMismatch {
        /// Digest of this build lock.
        expected: String,
        /// Digest recorded in the runtime profile.
        found: String,
    },
    /// The runtime profile's target triple differs from the recipe.
    #[error("runtime profile target does not match the runtime recipe")]
    TargetMismatch,
    /// The runtime profile's build tool name or version differs from the lock.
    #[error("runtime profile provider does not match the resolved provider pin")]
    ProviderMismatch,
    /// The runtime profile's PHP version differs from the recipe.
    #[error("runtime profile PHP version does not match the runtime recipe")]
    PhpVersionMismatch,
    /// The runtime profile's thread model differs from the recipe.
    #[error("runtime profile thread model does not match the runtime recipe")]
    ThreadModelMismatch,
    /// The runtime profile's extension list differs from the build lock.
    #[error("runtime profile extensions do not match the resolved build lock")]
    ExtensionsMismatch,
    /// The runtime profile's SAPI was not requested by the recipe.
    #[error("runtime profile SAPI does not match the runtime recipe")]
    SapiMismatch,
}
