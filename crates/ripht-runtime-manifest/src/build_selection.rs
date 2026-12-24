//! Shared PHP build names and selection records.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use thiserror::Error;
use toml_edit::{DocumentMut, Item, value};

use crate::PhpRelease;

/// Build names and their immutable generations.
pub const NAMES_FILE: &str = "names.toml";
/// The user's default PHP build.
pub const SELECTION_FILE: &str = "selection.toml";
/// Maximum byte length of a build store record.
pub const RECORD_BYTE_LIMIT: u64 = 256 * 1024;

/// A map from PHP build names to immutable generation ids.
pub type BuildNames = BTreeMap<BuildName, BuildId>;

/// A validated content identity for an immutable runtime generation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BuildId(String);

impl BuildId {
    /// Parses a lowercase SHA-256 generation identity.
    pub fn parse(value: impl Into<String>) -> Result<Self, BuildIdError> {
        let value = value.into();

        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(BuildIdError { value });
        }

        Ok(Self(value))
    }

    /// Returns the lowercase SHA-256 identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BuildId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An invalid runtime generation identity.
#[derive(Debug, Error)]
#[error("runtime generation identity must be one lowercase SHA-256 value, got `{value}`")]
pub struct BuildIdError {
    value: String,
}

/// A registered name for a PHP build.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BuildName(String);

impl BuildName {
    /// Parses up to 64 ASCII letters, digits, dots, dashes or underscores.
    ///
    /// The first character must be a letter or digit. `builtin` is reserved.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, BuildNameError> {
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
            return Err(BuildNameError);
        }

        Ok(Self(value.to_owned()))
    }

    /// Returns the registered name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BuildName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A build name that cannot be registered.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error(
    "a PHP build name must start with a letter or digit and have at most 64 ASCII letters, digits, dots, dashes or underscores. builtin is reserved"
)]
pub struct BuildNameError;

/// The default PHP build recorded in `selection.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildSelection {
    /// Exact registered name, after resolving a PHP branch such as `8.5`.
    pub name: BuildName,

    /// The selected generation's content id.
    pub build_id: BuildId,
}

/// Parses a build store's name map.
///
/// # Errors
/// Returns an error if a name or generation id is invalid.
pub fn parse_build_names(doc: &DocumentMut) -> io::Result<BuildNames> {
    doc.iter()
        .map(|(name, id)| {
            let name = BuildName::parse(name).map_err(invalid_record)?;
            let id = id
                .as_str()
                .ok_or_else(|| invalid_record("expected a generation id"))?;
            let id = BuildId::parse(id).map_err(invalid_record)?;
            Ok((name, id))
        })
        .collect()
}

/// Parses the default PHP build record.
///
/// # Errors
/// Returns an error if the build name or generation id is invalid.
pub fn parse_build_selection(doc: &DocumentMut) -> io::Result<BuildSelection> {
    let name = doc
        .get("name")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a build name"))?;
    let generation = doc
        .get("generation")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a generation id"))?;
    Ok(BuildSelection {
        name: BuildName::parse(name).map_err(invalid_record)?,
        build_id: BuildId::parse(generation).map_err(invalid_record)?,
    })
}

/// Writes a build store's name map in the form [`parse_build_names`] reads.
pub fn format_build_names(names: &BuildNames) -> String {
    let mut doc = DocumentMut::new();
    for (name, id) in names {
        doc[name.as_str()] = value(id.as_str());
    }
    doc.to_string()
}

/// Writes the default PHP build record in the form [`parse_build_selection`] reads.
pub fn format_build_selection(selection: &BuildSelection) -> String {
    let mut doc = DocumentMut::new();
    doc["name"] = value(selection.name.as_str());
    doc["generation"] = value(selection.build_id.as_str());
    doc.to_string()
}

fn invalid_record(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

/// Resolves a registered name or the newest installed release on a PHP branch.
pub fn resolve_build_name<'a>(
    names: &'a BuildNames,
    name: &BuildName,
) -> Option<(&'a BuildName, &'a BuildId)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id(digit: char) -> BuildId {
        BuildId::parse(digit.to_string().repeat(64)).unwrap()
    }

    #[test]
    fn written_names_read_back_unchanged() {
        let names = BuildNames::from([
            (BuildName::parse("8.5.14").unwrap(), id('a')),
            (BuildName::parse("custom-8.4").unwrap(), id('b')),
        ]);
        let doc = format_build_names(&names).parse::<DocumentMut>().unwrap();

        assert_eq!(parse_build_names(&doc).unwrap(), names);
    }

    #[test]
    fn a_written_selection_reads_back_unchanged() {
        let selection = BuildSelection {
            name: BuildName::parse("8.6.1").unwrap(),
            build_id: id('c'),
        };
        let doc = format_build_selection(&selection)
            .parse::<DocumentMut>()
            .unwrap();

        assert_eq!(parse_build_selection(&doc).unwrap(), selection);
    }
}
