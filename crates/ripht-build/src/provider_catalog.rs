//! Embedded catalog of reviewed `static-php-cli` builds.
//!
//! [`reviewed_static_php_cli_provider`] looks up the pinned upstream repository,
//! Git commit, `composer.lock` digest, license-export patch, `micro.sfx`
//! runtime, and final executable SHA-256 for a supported macOS or Linux target.

use std::collections::BTreeMap;

use ripht_runtime_manifest::{
    LicenseManifestError, PhpReleaseError, ProviderPin, RuntimeTargetTriple, check_php_release,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

const CATALOG_JSON: &str = include_str!("../provider-patches/static-php-cli-c81da11.json");
const PATCH_BYTES: &[u8] =
    include_bytes!("../provider-patches/static-php-cli-c81da11-license-resources.patch");
const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Catalog entry for one reviewed `static-php-cli` executable and every input
/// needed to rebuild and verify it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewedStaticPhpCliProvider {
    pin: ProviderPin,
    source_repository: String,
    source_commit: String,
    composer_lock_sha256: String,
    patch_path: String,
    patch_sha256: String,
    phar_sha256: String,
    micro_version: String,
    micro_url: String,
    micro_archive_sha256: String,
    micro_sha256: String,
}

impl ReviewedStaticPhpCliProvider {
    /// Returns the provider pin used to validate an executable before invocation.
    pub fn pin(&self) -> &ProviderPin {
        &self.pin
    }

    /// Returns the reviewed upstream repository.
    pub fn source_repository(&self) -> &str {
        &self.source_repository
    }

    /// Returns the exact reviewed upstream commit.
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Returns the exact Composer lock digest used to build the provider.
    pub fn composer_lock_sha256(&self) -> &str {
        &self.composer_lock_sha256
    }

    /// Returns the repository-relative reviewed patch path.
    pub fn patch_path(&self) -> &str {
        &self.patch_path
    }

    /// Returns the SHA-256 digest of the reviewed patch.
    pub fn patch_sha256(&self) -> &str {
        &self.patch_sha256
    }

    #[cfg(unix)]
    pub(crate) fn patch_bytes(&self) -> &'static [u8] {
        PATCH_BYTES
    }

    /// Returns the deterministic patched PHAR digest.
    pub fn phar_sha256(&self) -> &str {
        &self.phar_sha256
    }

    /// Returns the PHP micro runtime version used by the provider executable.
    pub fn micro_version(&self) -> &str {
        &self.micro_version
    }

    /// Returns the exact upstream micro archive URL.
    pub fn micro_url(&self) -> &str {
        &self.micro_url
    }

    /// Returns the exact upstream micro archive digest.
    pub fn micro_archive_sha256(&self) -> &str {
        &self.micro_archive_sha256
    }

    /// Returns the extracted micro executable digest.
    pub fn micro_sha256(&self) -> &str {
        &self.micro_sha256
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture(pin: ProviderPin) -> Self {
        let digest = "0".repeat(64);
        Self {
            pin,
            source_repository: "https://example.com/static-php-cli.git".to_string(),
            source_commit: "1".repeat(40),
            composer_lock_sha256: digest.clone(),
            patch_path: "fixture.patch".to_string(),
            patch_sha256: digest.clone(),
            phar_sha256: digest.clone(),
            micro_version: "fixture".to_string(),
            micro_url: "https://example.com/micro.tar.gz".to_string(),
            micro_archive_sha256: digest.clone(),
            micro_sha256: digest,
        }
    }
}

/// Looks up the reviewed `static-php-cli` catalog entry for `target`
/// (macOS or Linux on `aarch64` or `x86_64`).
pub fn reviewed_static_php_cli_provider(
    target: &RuntimeTargetTriple,
) -> Result<ReviewedStaticPhpCliProvider, ReviewedProviderError> {
    let catalog: Catalog = serde_json::from_str(CATALOG_JSON)?;
    if catalog.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(ReviewedProviderError::UnsupportedSchema {
            expected: CATALOG_SCHEMA_VERSION,
            found: catalog.schema_version,
        });
    }
    if catalog.provider != "static-php-cli" {
        return Err(ReviewedProviderError::UnexpectedProvider {
            found: catalog.provider,
        });
    }
    validate_source_commit(&catalog.source.commit)?;
    check_php_release(&catalog.micro_version).map_err(ReviewedProviderError::UnpatchedMicro)?;

    validate_digest(
        "source.composer_lock_sha256",
        &catalog.source.composer_lock_sha256,
    )?;
    validate_digest("patch.sha256", &catalog.patch.sha256)?;
    let embedded_patch_sha256 = format!("{:x}", Sha256::digest(PATCH_BYTES));
    if embedded_patch_sha256 != catalog.patch.sha256 {
        return Err(ReviewedProviderError::EmbeddedPatchDigestMismatch {
            expected: catalog.patch.sha256,
            found: embedded_patch_sha256,
        });
    }
    validate_digest("phar.sha256", &catalog.phar.sha256)?;
    let platform = platform_for(target)?;
    let target_record =
        catalog
            .targets
            .get(platform)
            .ok_or_else(|| ReviewedProviderError::MissingPlatform {
                platform: platform.to_string(),
            })?;
    if !target_record
        .execution_targets
        .iter()
        .any(|candidate| candidate == target.triple())
    {
        return Err(ReviewedProviderError::TargetNotDeclared {
            target: target.triple().to_string(),
            platform: platform.to_string(),
        });
    }
    validate_digest(
        "targets[].micro_archive_sha256",
        &target_record.micro_archive_sha256,
    )?;
    validate_digest("targets[].micro_sha256", &target_record.micro_sha256)?;
    validate_digest(
        "targets[].executable_sha256",
        &target_record.executable_sha256,
    )?;
    let pin = ProviderPin::new(
        catalog.provider,
        catalog.version,
        target.clone(),
        target_record.executable_sha256.clone(),
    )?;

    Ok(ReviewedStaticPhpCliProvider {
        pin,
        source_repository: catalog.source.repository,
        source_commit: catalog.source.commit,
        composer_lock_sha256: catalog.source.composer_lock_sha256,
        patch_path: catalog.patch.path,
        patch_sha256: catalog.patch.sha256,
        phar_sha256: catalog.phar.sha256,
        micro_version: catalog.micro_version,
        micro_url: target_record.micro_url.clone(),
        micro_archive_sha256: target_record.micro_archive_sha256.clone(),
        micro_sha256: target_record.micro_sha256.clone(),
    })
}

fn platform_for(target: &RuntimeTargetTriple) -> Result<&'static str, ReviewedProviderError> {
    match target.triple() {
        "aarch64-apple-darwin" => Ok("macos-aarch64"),
        "x86_64-apple-darwin" => Ok("macos-x86_64"),
        "aarch64-unknown-linux-gnu" | "aarch64-unknown-linux-musl" => Ok("linux-aarch64"),
        "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl" => Ok("linux-x86_64"),
        triple => Err(ReviewedProviderError::UnsupportedTarget {
            target: triple.to_string(),
        }),
    }
}

fn validate_digest(field: &'static str, digest: &str) -> Result<(), ReviewedProviderError> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(ReviewedProviderError::InvalidDigest { field });
    }
    Ok(())
}

fn validate_source_commit(commit: &str) -> Result<(), ReviewedProviderError> {
    if commit.len() != 40
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(ReviewedProviderError::InvalidSourceCommit);
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema_version: u32,
    provider: String,
    version: String,
    source: SourceRecord,
    patch: PatchRecord,
    phar: PharRecord,
    micro_version: String,
    targets: BTreeMap<String, TargetRecord>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceRecord {
    repository: String,
    commit: String,
    composer_lock_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchRecord {
    path: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PharRecord {
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetRecord {
    execution_targets: Vec<String>,
    micro_url: String,
    micro_archive_sha256: String,
    micro_sha256: String,
    executable_sha256: String,
}

/// Errors returned when loading a [`ReviewedStaticPhpCliProvider`] from the
/// embedded catalog.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ReviewedProviderError {
    /// The embedded catalog is not valid JSON.
    #[error("reviewed provider catalog is invalid: {0}")]
    Json(#[from] serde_json::Error),
    /// The embedded catalog uses an unsupported schema.
    #[error("reviewed provider catalog schema {found} is unsupported; expected {expected}")]
    UnsupportedSchema {
        /// Supported schema.
        expected: u32,
        /// Observed schema.
        found: u32,
    },
    /// The embedded catalog names a different provider.
    #[error("reviewed provider catalog names unexpected provider {found}")]
    UnexpectedProvider {
        /// Observed provider identifier.
        found: String,
    },
    /// The PHP micro runtime that executes the provider predates its branch's
    /// security floor.
    #[error("reviewed provider runs an unpatched PHP micro runtime: {0}")]
    UnpatchedMicro(PhpReleaseError),
    /// The reviewed source commit is not one exact lowercase Git object ID.
    #[error("reviewed provider source commit is not a canonical 40-character object ID")]
    InvalidSourceCommit,
    /// The requested target is outside the reviewed provider matrix.
    #[error("no reviewed Static PHP CLI provider exists for {target}")]
    UnsupportedTarget {
        /// Requested execution target.
        target: String,
    },
    /// The catalog omits the platform record required by a supported target.
    #[error("reviewed provider catalog omits platform {platform}")]
    MissingPlatform {
        /// Missing platform key.
        platform: String,
    },
    /// A platform record does not declare the requested exact execution target.
    #[error("reviewed provider platform {platform} does not declare target {target}")]
    TargetNotDeclared {
        /// Requested execution target.
        target: String,
        /// Provider platform key.
        platform: String,
    },
    /// A catalog digest is not canonical SHA-256 text.
    #[error("reviewed provider catalog field {field} is not a SHA-256 digest")]
    InvalidDigest {
        /// Invalid catalog field.
        field: &'static str,
    },
    /// The embedded patch bytes do not match the reviewed catalog.
    #[error("embedded provider patch digest mismatch: expected {expected}, found {found}")]
    EmbeddedPatchDigestMismatch {
        /// Digest recorded in the catalog.
        expected: String,
        /// Digest calculated from the embedded patch.
        found: String,
    },
    /// The provider pin violates runtime-manifest identity requirements.
    #[error("reviewed provider pin is invalid: {0}")]
    ProviderPin(#[from] LicenseManifestError),
}
