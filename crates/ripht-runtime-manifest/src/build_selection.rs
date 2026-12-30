//! Installed PHP build names, content IDs, and selection records.
//!
//! Ripht stores downloaded and locally compiled PHP builds under its build
//! store directory using two TOML files:
//!
//! - [`NAMES_FILE`] (`names.toml`) maps human-readable [`BuildName`] labels
//!   (such as `"8.5.14"` or `"custom-8.4"`) to content-addressed [`BuildId`]
//!   SHA-256 digests.
//! - [`SELECTION_FILE`] (`selection.toml`) records the user's default
//!   [`BuildSelection`] chosen by `ripht use --global`.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use thiserror::Error;
use toml_edit::{DocumentMut, Item, value};

use crate::PhpRelease;
use crate::digest::is_sha256;

/// The directory holding the store's builds by ID. An existing store keeps
/// its directory so worker leases, selections and relative links stay valid.
pub fn builds_by_id(store: &Path) -> &'static str {
    if store.join("generations").try_exists().unwrap_or(false)
        && !store.join("by-id").try_exists().unwrap_or(false)
    {
        "generations"
    } else {
        "by-id"
    }
}

/// File inside a build store mapping [`BuildName`] labels to [`BuildId`]
/// hashes (`names.toml`).
pub const NAMES_FILE: &str = "names.toml";
/// File inside a build store recording the user's default [`BuildSelection`]
/// (`selection.toml`).
pub const SELECTION_FILE: &str = "selection.toml";
/// Maximum byte size accepted when reading `names.toml` or `selection.toml`
/// (256 KiB).
pub const RECORD_BYTE_LIMIT: u64 = 256 * 1024;

/// Sorted map from installed PHP [`BuildName`] labels to content-addressed
/// [`BuildId`] hashes.
pub type BuildNames = BTreeMap<BuildName, BuildId>;

/// Validated lowercase 64-character SHA-256 hex digest identifying one
/// installed PHP build in the build store.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BuildId(String);

impl BuildId {
    /// Parses a 64-character lowercase SHA-256 hex digest.
    ///
    /// # Errors
    ///
    /// Returns [`BuildIdError`] if `value` is not exactly 64 lowercase hex
    /// characters (`[0-9a-f]`).
    pub fn parse(value: impl Into<String>) -> Result<Self, BuildIdError> {
        let value = value.into();

        if !is_sha256(&value) {
            return Err(BuildIdError { value });
        }

        Ok(Self(value))
    }

    /// Returns the lowercase SHA-256 hex digest string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BuildId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Error returned when a string is not a 64-character lowercase SHA-256 hex
/// [`BuildId`].
#[derive(Debug, Error)]
#[error("PHP build ID must be one lowercase SHA-256 value, got `{value}`")]
pub struct BuildIdError {
    value: String,
}

/// Validated label for an installed PHP build (such as `"8.5.14"`, `"8.5"`, or
/// `"custom-redis"`).
///
/// Must start with an ASCII letter or digit, be at most 64 bytes long, and
/// contain only ASCII letters, digits, `.`, `_`, or `-`. The name `"builtin"`
/// is reserved for the `ripht` CLI's bundled PHP runtime.
///
/// ```rust
/// use ripht_runtime_manifest::{BuildName, BuildNameError};
///
/// let name = BuildName::parse("8.5.14")?;
/// assert_eq!(name.as_str(), "8.5.14");
///
/// assert_eq!(BuildName::parse("builtin"), Err(BuildNameError));
/// assert_eq!(BuildName::parse("-bad"), Err(BuildNameError));
/// # Ok::<(), BuildNameError>(())
/// ```
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BuildName(String);

impl BuildName {
    /// Parses a build name of 1..=64 ASCII letters, digits, `.`, `_`, or `-`.
    ///
    /// The first character must be an ASCII letter or digit, and `"builtin"`
    /// is reserved.
    ///
    /// # Errors
    ///
    /// Returns [`BuildNameError`] if `value` is empty, longer than 64 bytes,
    /// starts with punctuation, contains invalid characters, or equals
    /// `"builtin"`.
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

    /// Returns the build name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BuildName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Error returned by [`BuildName::parse`] when a PHP build name is empty,
/// exceeds 64 bytes, starts with a non-alphanumeric character, contains
/// characters outside `[A-Za-z0-9._-]`, or uses the reserved name `"builtin"`.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error(
    "a PHP build name must start with a letter or digit and have at most 64 ASCII letters, digits, dots, dashes or underscores. builtin is reserved"
)]
pub struct BuildNameError;

/// The user's default PHP build as stored in [`SELECTION_FILE`]
/// (`selection.toml`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildSelection {
    /// Registered build name (for example, `"8.5.14"` after resolving a branch
    /// selector like `"8.5"`).
    pub name: BuildName,

    /// Content-addressed [`BuildId`] of the selected build.
    pub build_id: BuildId,
}

/// Parses a TOML document loaded from [`NAMES_FILE`] (`names.toml`).
///
/// # Errors
///
/// Returns an `io::Error` (`InvalidData`) if any key is not a valid
/// [`BuildName`] or any value is not a valid [`BuildId`] string.
pub fn parse_build_names(doc: &DocumentMut) -> io::Result<BuildNames> {
    doc.iter()
        .map(|(name, id)| {
            let name = BuildName::parse(name).map_err(invalid_record)?;
            let id = id
                .as_str()
                .ok_or_else(|| invalid_record("expected a build ID"))?;
            let id = BuildId::parse(id).map_err(invalid_record)?;
            Ok((name, id))
        })
        .collect()
}

/// Parses a TOML document loaded from [`SELECTION_FILE`] (`selection.toml`).
///
/// # Errors
///
/// Returns an `io::Error` (`InvalidData`) if `name` or `build_id` is missing
/// or fails [`BuildName::parse`] / [`BuildId::parse`].
pub fn parse_build_selection(doc: &DocumentMut) -> io::Result<BuildSelection> {
    let name = doc
        .get("name")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a build name"))?;
    let build_id = doc
        .get("build_id")
        .or_else(|| doc.get("generation"))
        .and_then(Item::as_str)
        .ok_or_else(|| invalid_record("expected a build ID"))?;
    Ok(BuildSelection {
        name: BuildName::parse(name).map_err(invalid_record)?,
        build_id: BuildId::parse(build_id).map_err(invalid_record)?,
    })
}

/// Formats a [`BuildNames`] map as TOML suitable for [`NAMES_FILE`] and
/// readable by [`parse_build_names`].
pub fn format_build_names(names: &BuildNames) -> String {
    let mut doc = DocumentMut::new();
    for (name, id) in names {
        doc[name.as_str()] = value(id.as_str());
    }
    doc.to_string()
}

/// Formats a [`BuildSelection`] as TOML suitable for [`SELECTION_FILE`] and
/// readable by [`parse_build_selection`].
pub fn format_build_selection(selection: &BuildSelection) -> String {
    let mut doc = DocumentMut::new();
    doc["name"] = value(selection.name.as_str());
    doc["build_id"] = value(selection.build_id.as_str());
    doc.to_string()
}

fn invalid_record(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

/// Looks up `name` in `names`, matching an exact build name first and falling
/// back to the newest installed PHP release on that branch (for example,
/// resolving `"8.5"` to `"8.5.14"` when both `"8.5.14"` and `"8.5.15"` exist,
/// picking `"8.5.15"`).
///
/// Returns `None` if neither an exact match nor a release on that branch is
/// installed.
///
/// ```rust
/// use ripht_runtime_manifest::{BuildId, BuildName, BuildNames, resolve_build_name};
///
/// let id_14 = BuildId::parse("a".repeat(64)).unwrap();
/// let id_15 = BuildId::parse("b".repeat(64)).unwrap();
/// let names = BuildNames::from([
///     (BuildName::parse("8.5.14").unwrap(), id_14),
///     (BuildName::parse("8.5.15").unwrap(), id_15.clone()),
/// ]);
///
/// let branch = BuildName::parse("8.5").unwrap();
/// let (matched, id) = resolve_build_name(&names, &branch).unwrap();
/// assert_eq!(matched.as_str(), "8.5.15");
/// assert_eq!(id, &id_15);
/// ```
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
