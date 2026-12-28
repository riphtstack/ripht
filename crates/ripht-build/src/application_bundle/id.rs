//! Content-addressed SHA-256 identifier for an [`ApplicationBundle`](super::ApplicationBundle).

use std::fmt;

use ripht_runtime_manifest::is_sha256;
use thiserror::Error;

/// Lowercase 64-character SHA-256 hash of an uncompressed application bundle archive.
///
/// Kept as a separate type from [`BuildId`](crate::BuildId) (which identifies
/// a PHP runtime generation) so application bundles and PHP runtimes cannot be
/// confused at compile time.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ApplicationBundleId(String);

impl ApplicationBundleId {
    /// Parses a 64-character lowercase hex SHA-256 bundle identifier.
    pub fn parse(value: impl Into<String>) -> Result<Self, ApplicationBundleIdError> {
        let value = value.into();

        if !is_sha256(&value) {
            return Err(ApplicationBundleIdError { value });
        }

        Ok(Self(value))
    }

    /// Returns the 64-character lowercase hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Wraps a digest this crate computed itself.
    #[cfg(unix)]
    pub(super) fn from_digest(hex: String) -> Self {
        debug_assert!(is_sha256(&hex));

        Self(hex)
    }
}

impl fmt::Display for ApplicationBundleId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ApplicationBundleId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// An invalid application bundle identity.
#[derive(Debug, Error)]
#[error("application bundle identity must be one lowercase SHA-256 value, got `{value}`")]
pub struct ApplicationBundleIdError {
    value: String,
}
