//! The content identity of an application bundle.

use std::fmt;

use thiserror::Error;

/// A validated content identity for an application bundle.
///
/// The value is the lowercase SHA-256 of the uncompressed archive bytes. It is
/// a different type from [`RuntimeGenerationId`](crate::RuntimeGenerationId),
/// which names a PHP runtime generation, so one cannot stand in for the other.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ApplicationBundleId(String);

impl ApplicationBundleId {
    /// Parses a lowercase SHA-256 bundle identity.
    pub fn parse(value: impl Into<String>) -> Result<Self, ApplicationBundleIdError> {
        let value = value.into();

        if !is_lowercase_sha256(&value) {
            return Err(ApplicationBundleIdError { value });
        }

        Ok(Self(value))
    }

    /// Returns the lowercase SHA-256 identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Wraps a digest this crate computed itself.
    #[cfg(unix)]
    pub(super) fn from_digest(hex: String) -> Self {
        debug_assert!(is_lowercase_sha256(&hex));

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

/// Whether `value` is exactly 64 lowercase hexadecimal digits.
pub(super) fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
