//! Manifest (`ripht-bundle.json`) stored as the first entry of every
//! [`ApplicationBundle`](super::ApplicationBundle).

use std::collections::BTreeSet;

use ripht_runtime_manifest::PhpExtensionName;
#[cfg(unix)]
use serde::{Deserialize, Serialize};

use super::error::ApplicationBundleError;
#[cfg(unix)]
use super::id::is_lowercase_sha256;

/// Schema version tag written into every `ripht-bundle.json` manifest.
pub const APPLICATION_BUNDLE_SCHEMA: &str = "ripht.application-bundle.v1";

/// Archive entry name of the JSON manifest, always the first member of a bundle.
///
/// Reserved: an application directory containing a file with this name (in any
/// ASCII case) cannot be packed into a bundle.
pub const APPLICATION_MANIFEST_MEMBER: &str = "ripht-bundle.json";

/// Maximum manifest size accepted during extraction, in bytes.
#[cfg(unix)]
pub(super) const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Metadata describing the PHP application inside an [`ApplicationBundle`](super::ApplicationBundle).
///
/// Stored as canonical two-space-indented JSON in [`APPLICATION_MANIFEST_MEMBER`].
/// [`Self::tree_sha256`] hashes only the application files—never the manifest
/// itself—so the unpacked directory hashes directly to `tree_sha256`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplicationManifest {
    tree_sha256: String,
    file_count: u64,
    entrypoint: String,
    php_extensions: BTreeSet<PhpExtensionName>,
}

#[cfg(unix)]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ManifestWire {
    schema: String,
    tree_sha256: String,
    file_count: u64,
    entrypoint: String,
    php_extensions: BTreeSet<PhpExtensionName>,
}

impl ApplicationManifest {
    /// Canonical tree digest of the application tree, lowercase hex.
    pub fn tree_sha256(&self) -> &str {
        &self.tree_sha256
    }

    /// Regular files in the application tree.
    pub fn file_count(&self) -> u64 {
        self.file_count
    }

    /// Relative path of the regular file that starts the application.
    pub fn entrypoint(&self) -> &str {
        &self.entrypoint
    }

    /// PHP extensions the application requires, sorted by name.
    pub fn php_extensions(&self) -> &BTreeSet<PhpExtensionName> {
        &self.php_extensions
    }

    #[cfg(unix)]
    pub(super) fn new(
        tree_sha256: String,
        file_count: u64,
        entrypoint: String,
        php_extensions: BTreeSet<PhpExtensionName>,
    ) -> Self {
        Self {
            tree_sha256,
            file_count,
            entrypoint,
            php_extensions,
        }
    }

    /// The exact bytes stored as the manifest member.
    #[cfg(unix)]
    pub(super) fn to_canonical_bytes(&self) -> Result<Vec<u8>, ApplicationBundleError> {
        serde_json::to_vec_pretty(&self.to_wire()).map_err(ApplicationBundleError::ManifestJson)
    }

    #[cfg(unix)]
    fn to_wire(&self) -> ManifestWire {
        ManifestWire {
            schema: APPLICATION_BUNDLE_SCHEMA.to_owned(),
            tree_sha256: self.tree_sha256.clone(),
            file_count: self.file_count,
            entrypoint: self.entrypoint.clone(),
            php_extensions: self.php_extensions.clone(),
        }
    }

    /// Parses manifest bytes and refuses anything but the canonical rendering.
    #[cfg(unix)]
    pub(super) fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, ApplicationBundleError> {
        let wire: ManifestWire =
            serde_json::from_slice(bytes).map_err(ApplicationBundleError::ManifestJson)?;

        if wire.schema != APPLICATION_BUNDLE_SCHEMA {
            return Err(ApplicationBundleError::ManifestSchemaMismatch {
                expected: APPLICATION_BUNDLE_SCHEMA,
                found: wire.schema,
            });
        }

        if !is_lowercase_sha256(&wire.tree_sha256) {
            return Err(ApplicationBundleError::ManifestTreeDigest {
                found: wire.tree_sha256,
            });
        }

        let entrypoint =
            crate::tree_identity::validate_file_path(&wire.entrypoint).map_err(|source| {
                ApplicationBundleError::InvalidEntrypoint {
                    entrypoint: wire.entrypoint.clone(),
                    source,
                }
            })?;
        let manifest = Self {
            tree_sha256: wire.tree_sha256,
            file_count: wire.file_count,
            entrypoint,
            php_extensions: wire.php_extensions,
        };

        if manifest.to_canonical_bytes()? != bytes {
            return Err(ApplicationBundleError::ManifestNotCanonical);
        }

        Ok(manifest)
    }

    /// Reads the manifest from the first member of `archive`.
    ///
    /// Nothing else is read or verified: the archive digest, the tree digest,
    /// and every later member stay unchecked until the archive is extracted.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::Tree`] when the first member is not
    /// the manifest, and the manifest errors when its content is invalid.
    #[cfg(unix)]
    pub fn from_archive<R: std::io::Read>(archive: R) -> Result<Self, ApplicationBundleError> {
        let bytes = crate::tree_identity::read_leading_member(
            archive,
            &crate::tree_identity::LeadingSpec {
                name: APPLICATION_MANIFEST_MEMBER,
                max_bytes: MAX_MANIFEST_BYTES,
            },
        )?;

        Self::from_canonical_bytes(&bytes)
    }

    /// Reads the manifest from the first member of `archive`.
    ///
    /// # Errors
    ///
    /// Always returns [`ApplicationBundleError::UnsupportedPlatform`]; bundles
    /// require a Unix platform.
    #[cfg(not(unix))]
    pub fn from_archive<R: std::io::Read>(_archive: R) -> Result<Self, ApplicationBundleError> {
        Err(ApplicationBundleError::UnsupportedPlatform)
    }
}
