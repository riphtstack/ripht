//! Shared PHP build names and selection records.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use thiserror::Error;
use toml_edit::{DocumentMut, Item};

use crate::PhpRelease;

/// Build names and their immutable generations.
pub const NAMES_FILE: &str = "names.toml";
/// The user's default PHP build.
pub const SELECTION_FILE: &str = "selection.toml";
/// Maximum byte length of a build store record.
pub const RECORD_BYTE_LIMIT: u64 = 256 * 1024;

/// A map from PHP build names to immutable generation ids.
pub type RuntimeBuildNames = BTreeMap<RuntimeBuildName, RuntimeGenerationId>;

/// A validated content identity for an immutable runtime generation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RuntimeGenerationId(String);

impl RuntimeGenerationId {
    /// Parses a lowercase SHA-256 generation identity.
    pub fn parse(value: impl Into<String>) -> Result<Self, RuntimeGenerationIdError> {
        let value = value.into();

        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(RuntimeGenerationIdError { value });
        }

        Ok(Self(value))
    }

    /// Returns the lowercase SHA-256 identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuntimeGenerationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An invalid runtime generation identity.
#[derive(Debug, Error)]
#[error("runtime generation identity must be one lowercase SHA-256 value, got `{value}`")]
pub struct RuntimeGenerationIdError {
    value: String,
}

/// A registered name for a PHP build.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RuntimeBuildName(String);

impl RuntimeBuildName {
    /// Parses up to 64 ASCII letters, digits, dots, dashes or underscores.
    ///
    /// The first character must be a letter or digit. `builtin` is reserved.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, RuntimeBuildNameError> {
        let value = value.as_ref();
        if value == "builtin"
            || value.len() > 64
            || !value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(RuntimeBuildNameError);
        }

        Ok(Self(value.to_owned()))
    }

    /// Returns the registered name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuntimeBuildName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A build name that cannot be registered.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error(
    "a PHP build name must start with a letter or digit and have at most 64 ASCII letters, digits, dots, dashes or underscores. builtin is reserved"
)]
pub struct RuntimeBuildNameError;

/// The default PHP build recorded in `selection.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeBuildSelection {
    /// Exact registered name, after resolving a PHP branch such as `8.5`.
    pub name: RuntimeBuildName,

    /// The selected generation's content id.
    pub generation: RuntimeGenerationId,
}

/// Parses a build store's name map.
///
/// # Errors
/// Returns an error if a name or generation id is invalid.
pub fn parse_build_names(doc: &DocumentMut) -> io::Result<RuntimeBuildNames> {
    doc.iter()
        .map(|(name, id)| {
            let name = RuntimeBuildName::parse(name).map_err(invalid_record)?;
            let id = id
                .as_str()
                .ok_or_else(|| invalid_record("expected a generation id"))?;
            let id = RuntimeGenerationId::parse(id).map_err(invalid_record)?;
            Ok((name, id))
        })
        .collect()
}

/// Parses the default PHP build record.
///
/// # Errors
/// Returns an error if the build name or generation id is invalid.
pub fn parse_build_selection(doc: &DocumentMut) -> io::Result<RuntimeBuildSelection> {
    let name = doc
        .get("name")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a build name"))?;
    let generation = doc
        .get("generation")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a generation id"))?;
    Ok(RuntimeBuildSelection {
        name: RuntimeBuildName::parse(name).map_err(invalid_record)?,
        generation: RuntimeGenerationId::parse(generation).map_err(invalid_record)?,
    })
}

fn invalid_record(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

/// Resolves a registered name or the newest installed release on a PHP branch.
pub fn resolve_build_name<'a>(
    names: &'a RuntimeBuildNames,
    name: &RuntimeBuildName,
) -> Option<(&'a RuntimeBuildName, &'a RuntimeGenerationId)> {
    if let Some(exact) = names.get_key_value(name) {
        return Some(exact);
    }

    names
        .iter()
        .filter_map(|(candidate, id)| {
            let release = PhpRelease::parse(candidate.as_str())?;
            (release.branch() == name.as_str()).then_some((release, candidate, id))
        })
        .max_by_key(|(release, _, _)| *release)
        .map(|(_, candidate, id)| (candidate, id))
}
