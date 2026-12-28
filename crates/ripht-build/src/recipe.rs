//! Build specifications for static PHP runtimes.
//!
//! A [`RuntimeRecipe`] describes what a PHP build should contain—its PHP
//! release, target platform, SAPIs (`cli` and `embed`), extensions, extra
//! packages, `php.ini` paths, and any pinned source overrides—without tying the
//! specification to a single machine or build tool.
//!
//! Ripht requires non-thread-safe PHP at or above each branch's security floor
//! (for example `8.4.29`, `8.5.14`, or `8.6.1`). Recipe validation enforces
//! that floor up front so unpatched PHP releases are rejected before any build
//! starts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ripht_runtime_manifest::{
    PhpReleaseError, ResolvedExtensions, RuntimeTargetTriple, RuntimeTargetTripleError,
    ThreadModel, ensure_php_release,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Schema version written into serialized [`RuntimeRecipe`] JSON.
pub const RUNTIME_RECIPE_SCHEMA_VERSION: u32 = 1;

/// Which PHP SAPI to compile into the runtime.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSapi {
    /// Command-line `bin/php` binary, used for tooling and verifying loaded extensions.
    Cli,
    /// Static `libphp` embed library linked directly into Ripht server executables.
    Embed,
}

/// Whether the build tool must compile native libraries from source or may reuse
/// prebuilt binary packages.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageSourcePolicy {
    /// Compile every package from source.
    SourceOnly,
    /// Reuse a provider's prebuilt binary package when one exists for the target.
    ///
    /// Even with `PreferBinary`, the resulting [`RuntimeBuildLock`](crate::RuntimeBuildLock)
    /// records the exact artifact kind, URL or source location, and SHA-256 digest
    /// used in the build.
    PreferBinary,
}

/// A SHA-256-pinned replacement source archive for one build artifact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceOverride {
    location: String,
    sha256: String,
}

/// Compiled-in `php.ini` search paths for a PHP build.
///
/// These correspond to PHP's `--with-config-file-path` and
/// `--with-config-file-scan-dir` build options.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PhpConfigurationLayout {
    file_path: Option<String>,
    scan_directory: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PhpConfigurationLayoutWire {
    file_path: Option<String>,
    scan_directory: Option<String>,
}

impl<'de> Deserialize<'de> for PhpConfigurationLayout {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = PhpConfigurationLayoutWire::deserialize(deserializer)?;
        let layout = Self {
            file_path: wire.file_path,
            scan_directory: wire.scan_directory,
        };
        layout.validate().map_err(de::Error::custom)?;
        Ok(layout)
    }
}

impl PhpConfigurationLayout {
    /// Returns the directory PHP searches for `php.ini` (`--with-config-file-path`).
    pub fn file_path(&self) -> Option<&str> {
        self.file_path.as_deref()
    }

    /// Returns the directory PHP scans for additional `.ini` files
    /// (`--with-config-file-scan-dir`).
    pub fn scan_directory(&self) -> Option<&str> {
        self.scan_directory.as_deref()
    }

    fn validate(&self) -> Result<(), RuntimeRecipeError> {
        if let Some(value) = &self.file_path {
            validate_value("php_configuration", "file_path", value)?;
        }
        if let Some(value) = &self.scan_directory {
            validate_value("php_configuration", "scan_directory", value)?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceOverrideWire {
    location: String,
    sha256: String,
}

impl<'de> Deserialize<'de> for SourceOverride {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = SourceOverrideWire::deserialize(deserializer)?;
        Self::new(wire.location, wire.sha256).map_err(de::Error::custom)
    }
}

impl SourceOverride {
    /// Creates a source override pinned to an exact lowercase SHA-256 digest.
    pub fn new(
        location: impl Into<String>,
        sha256: impl Into<String>,
    ) -> Result<Self, RuntimeRecipeError> {
        let source = Self {
            location: location.into(),
            sha256: sha256.into(),
        };
        source.validate()?;
        Ok(source)
    }

    /// Returns the URL or path where the replacement source archive lives.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Returns the expected lowercase 64-character SHA-256 digest.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    fn validate(&self) -> Result<(), RuntimeRecipeError> {
        validate_location("source_overrides", "location", &self.location)?;
        validate_sha256("source_overrides", "sha256", &self.sha256)
    }
}

/// Build specification for one static PHP runtime.
///
/// A recipe pins the PHP patch version, target triple, non-thread-safe thread
/// model, requested SAPIs, extensions, extra packages, optional `php.ini`
/// paths, and any source overrides. Lists are stored in sorted, deduplicated
/// order so [`RuntimeRecipe::to_json`] and [`RuntimeRecipe::sha256`] are
/// deterministic across machines.
///
/// # Example
///
/// ```rust
/// use ripht_build::{BuildSapi, PackageSourcePolicy, RuntimeRecipe};
/// use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let target = RuntimeTargetTriple::new("x86_64-unknown-linux-gnu")?;
/// let extensions = ExtensionInputs {
///     baseline: vec!["curl".into(), "mbstring".into(), "pdo_pgsql".into()],
///     ..ExtensionInputs::new()
/// }
/// .resolve()?;
///
/// let recipe = RuntimeRecipe::builder("8.4.29", target, extensions)
///     .sapi(BuildSapi::Cli)
///     .sapi(BuildSapi::Embed)
///     .package_source_policy(PackageSourcePolicy::PreferBinary)
///     .configuration_file_path("/etc/ripht/php")?
///     .build()?;
///
/// let json = recipe.to_json()?;
/// let round_trip = RuntimeRecipe::from_json(&json)?;
/// assert_eq!(round_trip, recipe);
/// assert_eq!(round_trip.php_version(), "8.4.29");
/// assert_eq!(round_trip.php_configuration().file_path(), Some("/etc/ripht/php"));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RuntimeRecipe {
    schema_version: u32,
    php_version: String,
    target: RuntimeTargetTriple,
    thread_model: ThreadModel,
    sapis: Vec<BuildSapi>,
    extensions: ResolvedExtensions,
    packages: Vec<String>,
    package_source_policy: PackageSourcePolicy,
    php_configuration: PhpConfigurationLayout,
    source_overrides: BTreeMap<String, SourceOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeRecipeWire {
    schema_version: u32,
    php_version: String,
    target: RuntimeTargetTriple,
    thread_model: ThreadModel,
    sapis: Vec<BuildSapi>,
    extensions: ResolvedExtensions,
    packages: Vec<String>,
    package_source_policy: PackageSourcePolicy,
    php_configuration: PhpConfigurationLayout,
    source_overrides: BTreeMap<String, SourceOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeTargetTripleJsonWire {
    triple: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PhpConfigurationLayoutJsonWire {
    file_path: Option<String>,
    scan_directory: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceOverrideJsonWire {
    location: String,
    sha256: String,
}

struct UniqueSourceOverrides(BTreeMap<String, SourceOverrideJsonWire>);

impl<'de> Deserialize<'de> for UniqueSourceOverrides {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueSourceOverridesVisitor;

        impl<'de> de::Visitor<'de> for UniqueSourceOverridesVisitor {
            type Value = UniqueSourceOverrides;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map with unique source-override names")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut overrides: BTreeMap<String, SourceOverrideJsonWire> = BTreeMap::new();
                while let Some((name, source)) = map.next_entry()? {
                    if overrides.insert(name, source).is_some() {
                        return Err(de::Error::custom("duplicate source override"));
                    }
                }
                Ok(UniqueSourceOverrides(overrides))
            }
        }

        deserializer.deserialize_map(UniqueSourceOverridesVisitor)
    }
}

impl<'de> Deserialize<'de> for RuntimeRecipe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RuntimeRecipeWire::deserialize(deserializer)?;
        Self::from_wire(wire).map_err(de::Error::custom)
    }
}

impl RuntimeRecipe {
    /// Starts building a recipe for one PHP release, target platform, and
    /// resolved extension set.
    ///
    /// The builder defaults to non-thread-safe PHP (`ThreadModel::Nts`) and
    /// [`PackageSourcePolicy::SourceOnly`]. Add at least one SAPI (usually both
    /// [`BuildSapi::Cli`] and [`BuildSapi::Embed`]) before calling
    /// [`RuntimeRecipeBuilder::build`].
    pub fn builder(
        php_version: impl Into<String>,
        target: RuntimeTargetTriple,
        extensions: ResolvedExtensions,
    ) -> RuntimeRecipeBuilder {
        RuntimeRecipeBuilder {
            php_version: php_version.into(),
            target,
            extensions,
            thread_model: ThreadModel::Nts,
            sapis: BTreeSet::new(),
            packages: BTreeSet::new(),
            package_source_policy: PackageSourcePolicy::SourceOnly,
            php_configuration: PhpConfigurationLayout::default(),
            source_overrides: BTreeMap::new(),
        }
    }

    /// Serializes this validated recipe to deterministic pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, RuntimeRecipeJsonError> {
        self.ensure_valid()?;
        serde_json::to_string_pretty(self).map_err(RuntimeRecipeJsonError::Json)
    }

    /// Parses recipe JSON and rejects unknown fields, wrong schema versions, or
    /// unsorted lists.
    pub fn from_json(input: &str) -> Result<Self, RuntimeRecipeJsonError> {
        let mut envelope =
            SchemaJsonObject::from_json(input).map_err(RuntimeRecipeJsonError::Json)?;
        if envelope.schema_version != RUNTIME_RECIPE_SCHEMA_VERSION {
            return Err(RuntimeRecipeJsonError::Invalid(
                RuntimeRecipeError::UnsupportedSchemaVersion {
                    expected: RUNTIME_RECIPE_SCHEMA_VERSION,
                    found: envelope.schema_version,
                },
            ));
        }
        envelope
            .reject_unknown(&[
                "php_version",
                "target",
                "thread_model",
                "sapis",
                "extensions",
                "packages",
                "package_source_policy",
                "php_configuration",
                "source_overrides",
            ])
            .map_err(RuntimeRecipeJsonError::Json)?;

        let target: RuntimeTargetTripleJsonWire =
            parse_required_raw(envelope.take("target"), "target")?;
        let php_configuration: PhpConfigurationLayoutJsonWire =
            parse_required_raw(envelope.take("php_configuration"), "php_configuration")?;
        let source_overrides: UniqueSourceOverrides =
            parse_required_raw(envelope.take("source_overrides"), "source_overrides")?;
        let wire = RuntimeRecipeWire {
            schema_version: envelope.schema_version,
            php_version: parse_required_raw(envelope.take("php_version"), "php_version")?,
            target: RuntimeTargetTriple::new(target.triple)
                .map_err(RuntimeRecipeError::InvalidTarget)?,
            thread_model: parse_required_raw(envelope.take("thread_model"), "thread_model")?,
            sapis: parse_required_raw(envelope.take("sapis"), "sapis")?,
            extensions: parse_required_raw(envelope.take("extensions"), "extensions")?,
            packages: parse_required_raw(envelope.take("packages"), "packages")?,
            package_source_policy: parse_required_raw(
                envelope.take("package_source_policy"),
                "package_source_policy",
            )?,
            php_configuration: PhpConfigurationLayout {
                file_path: php_configuration.file_path,
                scan_directory: php_configuration.scan_directory,
            },
            source_overrides: source_overrides
                .0
                .into_iter()
                .map(|(name, source)| {
                    SourceOverride::new(source.location, source.sha256).map(|source| (name, source))
                })
                .collect::<Result<_, _>>()?,
        };
        Self::from_wire(wire).map_err(RuntimeRecipeJsonError::Invalid)
    }

    /// Returns the lowercase SHA-256 hash of [`Self::to_json`].
    pub fn sha256(&self) -> Result<String, RuntimeRecipeJsonError> {
        let json = self.to_json()?;
        Ok(format!("{:x}", Sha256::digest(json.as_bytes())))
    }

    /// Returns the requested PHP release (for example `"8.5.14"`).
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the target platform triple this PHP build runs on.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns the PHP thread model (always non-thread-safe for Ripht).
    pub fn thread_model(&self) -> ThreadModel {
        self.thread_model
    }

    /// Returns the requested SAPIs in sorted order.
    pub fn sapis(&self) -> &[BuildSapi] {
        &self.sapis
    }

    /// Returns the requested PHP extensions along with what asked for each one.
    pub fn extensions(&self) -> &ResolvedExtensions {
        &self.extensions
    }

    /// Returns extra native packages to install in sorted order.
    pub fn packages(&self) -> &[String] {
        &self.packages
    }

    /// Returns whether native packages must be compiled from source or may use
    /// prebuilt binaries.
    pub fn package_source_policy(&self) -> PackageSourcePolicy {
        self.package_source_policy
    }

    /// Returns the compiled-in `php.ini` search paths.
    pub fn php_configuration(&self) -> &PhpConfigurationLayout {
        &self.php_configuration
    }

    /// Returns any caller-supplied source archive overrides keyed by artifact name.
    pub fn source_overrides(&self) -> &BTreeMap<String, SourceOverride> {
        &self.source_overrides
    }

    /// Checks that the PHP version meets its security floor, at least one SAPI
    /// is requested, and all lists are sorted and valid.
    pub fn ensure_valid(&self) -> Result<(), RuntimeRecipeError> {
        if self.schema_version != RUNTIME_RECIPE_SCHEMA_VERSION {
            return Err(RuntimeRecipeError::UnsupportedSchemaVersion {
                expected: RUNTIME_RECIPE_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_version(&self.php_version)?;
        validate_sorted_unique("sapis", &self.sapis)?;
        if self.sapis.is_empty() {
            return Err(RuntimeRecipeError::MissingSapi);
        }
        validate_names("packages", &self.packages)?;
        self.php_configuration.validate()?;
        for (artifact, source) in &self.source_overrides {
            validate_name("source_overrides", artifact)?;
            source.validate()?;
        }
        Ok(())
    }

    fn from_wire(wire: RuntimeRecipeWire) -> Result<Self, RuntimeRecipeError> {
        let recipe = Self {
            schema_version: wire.schema_version,
            php_version: wire.php_version,
            target: wire.target,
            thread_model: wire.thread_model,
            sapis: wire.sapis,
            extensions: wire.extensions,
            packages: wire.packages,
            package_source_policy: wire.package_source_policy,
            php_configuration: wire.php_configuration,
            source_overrides: wire.source_overrides,
        };
        recipe.ensure_valid()?;
        Ok(recipe)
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

fn required<T>(value: Option<T>, field: &'static str) -> Result<T, RuntimeRecipeJsonError> {
    value.ok_or(RuntimeRecipeJsonError::Invalid(
        RuntimeRecipeError::MissingField { field },
    ))
}

fn parse_required_raw<T>(
    value: Option<Box<RawValue>>,
    field: &'static str,
) -> Result<T, RuntimeRecipeJsonError>
where
    T: for<'de> Deserialize<'de>,
{
    let value = required(value, field)?;
    serde_json::from_str(value.get()).map_err(RuntimeRecipeJsonError::Json)
}

/// Builder for a validated [`RuntimeRecipe`].
///
/// Created by [`RuntimeRecipe::builder`]. Sets are sorted and deduplicated
/// automatically when [`Self::build`] runs.
#[derive(Debug)]
pub struct RuntimeRecipeBuilder {
    php_version: String,
    target: RuntimeTargetTriple,
    extensions: ResolvedExtensions,
    thread_model: ThreadModel,
    sapis: BTreeSet<BuildSapi>,
    packages: BTreeSet<String>,
    package_source_policy: PackageSourcePolicy,
    php_configuration: PhpConfigurationLayout,
    source_overrides: BTreeMap<String, SourceOverride>,
}

impl RuntimeRecipeBuilder {
    /// Adds one PHP SAPI to build (typically [`BuildSapi::Cli`] and [`BuildSapi::Embed`]).
    pub fn sapi(mut self, sapi: BuildSapi) -> Self {
        self.sapis.insert(sapi);
        self
    }

    /// Adds an extra native library or package to include in the build.
    pub fn package(mut self, package: impl Into<String>) -> Self {
        self.packages.insert(package.into());
        self
    }

    /// Sets whether native packages must be compiled from source or may use
    /// prebuilt binaries.
    pub fn package_source_policy(mut self, policy: PackageSourcePolicy) -> Self {
        self.package_source_policy = policy;
        self
    }

    /// Sets the compiled-in `php.ini` directory (`--with-config-file-path`).
    pub fn configuration_file_path(
        mut self,
        value: impl Into<String>,
    ) -> Result<Self, RuntimeRecipeError> {
        if self.php_configuration.file_path.is_some() {
            return Err(RuntimeRecipeError::DuplicateSetting {
                field: "php_configuration.file_path",
            });
        }
        let value = value.into();
        validate_value("php_configuration", "file_path", &value)?;
        self.php_configuration.file_path = Some(value);
        Ok(self)
    }

    /// Sets the compiled-in directory PHP scans for `.ini` files
    /// (`--with-config-file-scan-dir`).
    pub fn configuration_scan_directory(
        mut self,
        value: impl Into<String>,
    ) -> Result<Self, RuntimeRecipeError> {
        if self.php_configuration.scan_directory.is_some() {
            return Err(RuntimeRecipeError::DuplicateSetting {
                field: "php_configuration.scan_directory",
            });
        }
        let value = value.into();
        validate_value("php_configuration", "scan_directory", &value)?;
        self.php_configuration.scan_directory = Some(value);
        Ok(self)
    }

    /// Pins a custom source archive URL or path and SHA-256 digest for one
    /// artifact in the build.
    pub fn source_override(
        mut self,
        artifact: impl Into<String>,
        location: impl Into<String>,
        sha256: impl Into<String>,
    ) -> Result<Self, RuntimeRecipeError> {
        let artifact = artifact.into();
        validate_name("source_overrides", &artifact)?;
        let source = SourceOverride::new(location, sha256)?;
        if self.source_overrides.insert(artifact, source).is_some() {
            return Err(RuntimeRecipeError::DuplicateSetting {
                field: "source_overrides",
            });
        }
        Ok(self)
    }

    /// Validates all fields and returns the finished [`RuntimeRecipe`].
    pub fn build(self) -> Result<RuntimeRecipe, RuntimeRecipeError> {
        let recipe = RuntimeRecipe {
            schema_version: RUNTIME_RECIPE_SCHEMA_VERSION,
            php_version: self.php_version,
            target: self.target,
            thread_model: self.thread_model,
            sapis: self.sapis.into_iter().collect(),
            extensions: self.extensions,
            packages: self.packages.into_iter().collect(),
            package_source_policy: self.package_source_policy,
            php_configuration: self.php_configuration,
            source_overrides: self.source_overrides,
        };
        recipe.ensure_valid()?;
        Ok(recipe)
    }
}

/// `major.minor.patch`, where the patch may carry PHP's own prerelease suffix (`8.6.0RC4`):
/// the form `PHP_VERSION` reports, with no separator before the suffix. The release must also
/// meet its branch's security floor.
fn validate_version(value: &str) -> Result<(), RuntimeRecipeError> {
    let components = value.split('.').collect::<Vec<_>>();
    let valid = components.len() == 3
        && is_version_number(components[0])
        && is_version_number(components[1])
        && is_patch(components[2]);

    if !valid {
        return Err(RuntimeRecipeError::InvalidPhpVersion {
            value: value.to_string(),
        });
    }
    ensure_php_release(value).map_err(RuntimeRecipeError::UnpatchedPhp)?;
    Ok(())
}

fn is_version_number(component: &str) -> bool {
    !component.is_empty()
        && component.bytes().all(|byte| byte.is_ascii_digit())
        && !(component.len() > 1 && component.starts_with('0'))
}

fn is_patch(component: &str) -> bool {
    let digits = component.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = component.split_at(digits);

    is_version_number(number) && (suffix.is_empty() || is_prerelease(suffix))
}

fn is_prerelease(suffix: &str) -> bool {
    ["alpha", "beta", "RC"].iter().any(|stage| {
        suffix
            .strip_prefix(stage)
            .is_some_and(|serial| is_version_number(serial) && serial != "0")
    })
}

fn validate_names(field: &'static str, values: &[String]) -> Result<(), RuntimeRecipeError> {
    for value in values {
        validate_name(field, value)?;
    }
    for pair in values.windows(2) {
        if pair[0] >= pair[1] {
            return Err(RuntimeRecipeError::NotCanonical { field });
        }
    }
    Ok(())
}

fn validate_name(field: &'static str, value: &str) -> Result<(), RuntimeRecipeError> {
    if value.is_empty()
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'+' | b'-' | b'.' | b'_')
        })
    {
        return Err(RuntimeRecipeError::InvalidName {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn validate_sorted_unique<T: Ord>(
    field: &'static str,
    values: &[T],
) -> Result<(), RuntimeRecipeError> {
    if values.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(RuntimeRecipeError::NotCanonical { field });
    }
    Ok(())
}

fn validate_value(field: &'static str, name: &str, value: &str) -> Result<(), RuntimeRecipeError> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(RuntimeRecipeError::InvalidValue {
            field,
            name: name.to_string(),
        });
    }
    Ok(())
}

fn validate_location(
    field: &'static str,
    name: &str,
    value: &str,
) -> Result<(), RuntimeRecipeError> {
    if value.trim() != value {
        return Err(RuntimeRecipeError::InvalidValue {
            field,
            name: name.to_string(),
        });
    }

    validate_value(field, name, value)
}

fn validate_sha256(field: &'static str, name: &str, value: &str) -> Result<(), RuntimeRecipeError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(RuntimeRecipeError::InvalidSha256 {
            field,
            name: name.to_string(),
        });
    }
    Ok(())
}

/// Errors returned when constructing or validating a [`RuntimeRecipe`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeRecipeError {
    /// A required field is missing from the recipe JSON.
    #[error("missing required runtime recipe field {field}")]
    MissingField {
        /// Name of the missing field.
        field: &'static str,
    },
    /// The target platform triple is invalid.
    #[error(transparent)]
    InvalidTarget(#[from] RuntimeTargetTripleError),
    /// The PHP version string is not in `major.minor.patch` form (with optional
    /// PHP prerelease suffix such as `8.6.0RC4`).
    #[error("invalid PHP version {value:?}")]
    InvalidPhpVersion {
        /// Rejected PHP version string.
        value: String,
    },
    /// The PHP release is unsupported or older than its branch's security floor.
    #[error(transparent)]
    UnpatchedPhp(PhpReleaseError),
    /// The recipe did not request any PHP SAPI.
    #[error("runtime recipe must request at least one SAPI")]
    MissingSapi,
    /// A package or source-override name contains invalid characters.
    #[error("invalid {field} name {value:?}")]
    InvalidName {
        /// Recipe field containing the rejected name.
        field: &'static str,
        /// Rejected name.
        value: String,
    },
    /// A configuration path or override location is empty or contains control characters.
    #[error("invalid value for {field}.{name}")]
    InvalidValue {
        /// Recipe section containing the rejected value.
        field: &'static str,
        /// Field or key name whose value was rejected.
        name: String,
    },
    /// A source override digest is not 64 lowercase hexadecimal characters.
    #[error("invalid SHA-256 value for {field}.{name}")]
    InvalidSha256 {
        /// Recipe section containing the rejected digest.
        field: &'static str,
        /// Key whose digest was rejected.
        name: String,
    },
    /// A single-valued builder setting was provided more than once.
    #[error("duplicate runtime recipe setting {field}")]
    DuplicateSetting {
        /// Setting that was specified twice.
        field: &'static str,
    },
    /// A list in the recipe is not sorted or contains duplicate entries.
    #[error("{field} must be sorted and unique")]
    NotCanonical {
        /// Field whose entries are unsorted or duplicated.
        field: &'static str,
    },
    /// The recipe JSON uses an unsupported schema version.
    #[error("unsupported runtime-recipe schema version {found}; expected {expected}")]
    UnsupportedSchemaVersion {
        /// Schema version this crate supports.
        expected: u32,
        /// Schema version found in the JSON.
        found: u32,
    },
}

/// Errors returned when encoding or decoding [`RuntimeRecipe`] JSON.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeRecipeJsonError {
    /// The input could not be parsed or serialized as JSON.
    #[error("invalid runtime-recipe JSON: {0}")]
    Json(#[source] serde_json::Error),
    /// The JSON decoded, but its values failed recipe validation.
    #[error(transparent)]
    Invalid(#[from] RuntimeRecipeError),
}
