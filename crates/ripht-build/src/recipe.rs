//! Provider-independent PHP runtime construction inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ripht_runtime_manifest::{
    PhpReleaseError, ResolvedExtensions, RuntimeTargetTriple, RuntimeTargetTripleError,
    ThreadModel, check_php_release,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Schema version for [`RuntimeRecipe`].
pub const RUNTIME_RECIPE_SCHEMA_VERSION: u32 = 1;

/// PHP SAPI requested from a runtime provider.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSapi {
    /// PHP command-line executable used for tooling and smoke probes.
    Cli,
    /// Static embed SAPI linked into Ripht workers.
    Embed,
}

/// How a provider may satisfy native package inputs.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageSourcePolicy {
    /// Build every package from its reviewed source input.
    SourceOnly,
    /// Prefer a provider binary package during resolution.
    ///
    /// Execution still requires an immutable build lock containing the exact
    /// source kind, location, and digest selected for every artifact.
    PreferBinary,
}

/// Digest-pinned replacement for one provider artifact source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceOverride {
    location: String,
    sha256: String,
}

/// Provider-neutral PHP configuration paths compiled into one runtime.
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
    /// Returns the compiled PHP configuration-file directory.
    pub fn file_path(&self) -> Option<&str> {
        self.file_path.as_deref()
    }

    /// Returns the compiled PHP configuration scan directory.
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
    /// Creates a source override with an exact SHA-256 identity.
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

    /// Returns the provider-readable source location.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Returns the required lowercase SHA-256 digest.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    fn validate(&self) -> Result<(), RuntimeRecipeError> {
        validate_location("source_overrides", "location", &self.location)?;
        validate_sha256("source_overrides", "sha256", &self.sha256)
    }
}

/// Canonical provider-independent inputs for one PHP runtime build.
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
    /// Starts a recipe for one PHP version and target.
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

    /// Returns deterministic pretty JSON for this validated recipe.
    pub fn to_json(&self) -> Result<String, RuntimeRecipeJsonError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(RuntimeRecipeJsonError::Json)
    }

    /// Parses and validates deterministic recipe JSON.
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

    /// Returns the SHA-256 identity of the canonical JSON recipe.
    pub fn sha256(&self) -> Result<String, RuntimeRecipeJsonError> {
        let json = self.to_json()?;
        Ok(format!("{:x}", Sha256::digest(json.as_bytes())))
    }

    /// Returns the requested PHP version.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the requested target.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns the required PHP thread model.
    pub fn thread_model(&self) -> ThreadModel {
        self.thread_model
    }

    /// Returns requested SAPIs in canonical order.
    pub fn sapis(&self) -> &[BuildSapi] {
        &self.sapis
    }

    /// Returns the requested PHP extensions with the inputs that asked for each.
    pub fn extensions(&self) -> &ResolvedExtensions {
        &self.extensions
    }

    /// Returns provider packages in canonical order.
    pub fn packages(&self) -> &[String] {
        &self.packages
    }

    /// Returns the package-source selection policy.
    pub fn package_source_policy(&self) -> PackageSourcePolicy {
        self.package_source_policy
    }

    /// Returns provider-neutral PHP configuration paths.
    pub fn php_configuration(&self) -> &PhpConfigurationLayout {
        &self.php_configuration
    }

    /// Returns caller-supplied artifact source overrides.
    pub fn source_overrides(&self) -> &BTreeMap<String, SourceOverride> {
        &self.source_overrides
    }

    /// Validates canonical ordering and portable values.
    pub fn validate(&self) -> Result<(), RuntimeRecipeError> {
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
        recipe.validate()?;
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

/// Canonical builder for [`RuntimeRecipe`].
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
    /// Requests one PHP SAPI.
    pub fn sapi(mut self, sapi: BuildSapi) -> Self {
        self.sapis.insert(sapi);
        self
    }

    /// Requests one provider package.
    pub fn package(mut self, package: impl Into<String>) -> Self {
        self.packages.insert(package.into());
        self
    }

    /// Selects how provider package inputs may be resolved.
    pub fn package_source_policy(mut self, policy: PackageSourcePolicy) -> Self {
        self.package_source_policy = policy;
        self
    }

    /// Sets the directory containing the compiled PHP configuration file.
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

    /// Sets the directory PHP scans for additional configuration files.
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

    /// Overrides the source location for one provider artifact.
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

    /// Validates and creates the canonical recipe.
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
        recipe.validate()?;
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
    check_php_release(value).map_err(RuntimeRecipeError::UnpatchedPhp)?;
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

/// Invalid or noncanonical runtime-recipe data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeRecipeError {
    /// A required current-schema field is missing.
    #[error("missing required runtime recipe field {field}")]
    MissingField {
        /// Missing field name.
        field: &'static str,
    },
    /// The runtime target triple is invalid.
    #[error(transparent)]
    InvalidTarget(#[from] RuntimeTargetTripleError),
    /// The requested PHP version is not a portable provider version.
    #[error("invalid PHP version {value:?}")]
    InvalidPhpVersion {
        /// Rejected value.
        value: String,
    },
    /// The PHP release is unsupported or predates its branch's security floor.
    #[error(transparent)]
    UnpatchedPhp(PhpReleaseError),
    /// No SAPI was requested.
    #[error("runtime recipe must request at least one SAPI")]
    MissingSapi,
    /// A package, option, or source identifier is invalid.
    #[error("invalid {field} name {value:?}")]
    InvalidName {
        /// Field containing the invalid name.
        field: &'static str,
        /// Rejected name.
        value: String,
    },
    /// A map value is empty, contains NUL, or contains control characters.
    #[error("invalid value for {field}.{name}")]
    InvalidValue {
        /// Map containing the invalid value.
        field: &'static str,
        /// Key whose value was invalid.
        name: String,
    },
    /// A required source digest is not lowercase SHA-256.
    #[error("invalid SHA-256 value for {field}.{name}")]
    InvalidSha256 {
        /// Map containing the invalid digest.
        field: &'static str,
        /// Key whose digest was invalid.
        name: String,
    },
    /// One single-valued recipe setting was declared more than once.
    #[error("duplicate runtime recipe setting {field}")]
    DuplicateSetting {
        /// Repeated setting.
        field: &'static str,
    },
    /// Serialized values are duplicated or not sorted.
    #[error("{field} must be sorted and unique")]
    NotCanonical {
        /// Noncanonical field.
        field: &'static str,
    },
    /// The recipe schema is unsupported.
    #[error("unsupported runtime-recipe schema version {found}; expected {expected}")]
    UnsupportedSchemaVersion {
        /// Supported schema version.
        expected: u32,
        /// Version found in the recipe.
        found: u32,
    },
}

/// Serialization or validation failure for runtime-recipe JSON.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimeRecipeJsonError {
    /// JSON could not be encoded or decoded.
    #[error("invalid runtime-recipe JSON: {0}")]
    Json(#[source] serde_json::Error),
    /// Decoded JSON violates the recipe contract.
    #[error(transparent)]
    Invalid(#[from] RuntimeRecipeError),
}
