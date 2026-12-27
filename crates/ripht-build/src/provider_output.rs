//! Validated `static-php-cli` build output and binding it into a [`RuntimeBuildLock`].
//!
//! After `static-php-cli` finishes building PHP, [`read_static_php_cli_output`](crate::read_static_php_cli_output)
//! reads its workspace into a [`StaticPhpCliOutput`]. Calling
//! [`source_build_lock`] (for builds run from a `static-php-cli` source checkout)
//! or [`StaticPhpCliProvider::build_lock`](crate::StaticPhpCliProvider::build_lock)
//! (for builds run from a pinned executable) turns that output into a
//! [`RuntimeBuildLock`].

use std::io::Write as _;
use std::path::Path;

use ripht_runtime_manifest::{BuiltExtensions, ProviderPin, RuntimeTargetTriple};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(unix)]
use crate::ProviderPlanError;
use crate::{
    ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock, RuntimeBuildLockCreateError,
    RuntimeRecipe,
};

/// Validated extensions and downloaded artifacts read from a finished
/// `static-php-cli` workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticPhpCliOutput {
    recipe_sha256: String,
    provider_version: String,
    php_version: String,
    target: RuntimeTargetTriple,
    resolved_extensions: BuiltExtensions,
    artifacts: Vec<ResolvedArtifact>,
}

impl StaticPhpCliOutput {
    pub(crate) fn new_validated(
        recipe_sha256: String,
        provider_version: impl Into<String>,
        php_version: impl Into<String>,
        target: RuntimeTargetTriple,
        resolved_extensions: BuiltExtensions,
        artifacts: Vec<ResolvedArtifact>,
    ) -> Self {
        Self {
            recipe_sha256,
            provider_version: provider_version.into(),
            php_version: php_version.into(),
            target,
            resolved_extensions,
            artifacts,
        }
    }

    /// Returns the `static-php-cli` version recorded in `buildroot/build-manifest.json`.
    pub fn provider_version(&self) -> &str {
        &self.provider_version
    }

    /// Returns the exact PHP version built (for example `"8.5.14"`).
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the target triple this output was built for.
    pub fn target(&self) -> &RuntimeTargetTriple {
        &self.target
    }

    /// Returns all static PHP extensions compiled into the build along with
    /// each extension's origin, version, and artifact reference.
    pub fn resolved_extensions(&self) -> &BuiltExtensions {
        &self.resolved_extensions
    }

    /// Returns every downloaded source or binary artifact with its SHA-256 digest.
    pub fn artifacts(&self) -> &[ResolvedArtifact] {
        &self.artifacts
    }
}

/// Errors returned when validating a [`StaticPhpCliOutput`] into a [`RuntimeBuildLock`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProviderOutputError {
    /// The recipe cannot be built by this native provider.
    #[cfg(unix)]
    #[error(transparent)]
    Plan(#[from] ProviderPlanError),
    /// The supplied recipe identity could not be computed.
    #[error("could not compute runtime recipe identity: {0}")]
    RecipeIdentity(#[source] crate::RuntimeRecipeJsonError),
    /// Provider output was validated against another recipe.
    #[error("provider output belongs to another runtime recipe")]
    RecipeMismatch,
    /// A replay resolved bytes or identities different from its build lock.
    #[error("provider replay output differs from the runtime build lock")]
    ReplayMismatch,
    /// Provider output came from another Static PHP CLI release.
    #[error("provider version mismatch: expected {expected:?}, found {found:?}")]
    ProviderVersionMismatch {
        /// Reviewed provider version.
        expected: String,
        /// Version recorded by the provider output.
        found: String,
    },
    /// The provider resolved another PHP patch release.
    #[error("resolved PHP version mismatch: expected {expected:?}, found {found:?}")]
    PhpVersionMismatch {
        /// Recipe patch version.
        expected: String,
        /// Provider-reported patch version.
        found: String,
    },
    /// The provider emitted artifacts for another target.
    #[error("provider output target mismatch: expected {expected:?}, found {found:?}")]
    TargetMismatch {
        /// Recipe target.
        expected: String,
        /// Provider output target.
        found: String,
    },
    /// The provider output omitted the PHP source archive identity.
    #[error("provider output is missing the php-src source identity")]
    MissingPhpSource,
    /// The provider labeled PHP source bytes as a binary artifact.
    #[error("provider output must resolve php-src as a source artifact")]
    PhpSourceNotSource,
    /// Artifact identities violate the immutable build-lock contract.
    #[error(transparent)]
    BuildLock(#[from] RuntimeBuildLockCreateError),
}

/// Seals a [`StaticPhpCliOutput`] from a `static-php-cli` source checkout into
/// a [`RuntimeBuildLock`].
///
/// Checks that `output` matches `recipe`'s hash, PHP version, target triple,
/// and `provider`'s version, and that `php-src` resolved as a source artifact.
pub fn source_build_lock(
    recipe: &RuntimeRecipe,
    output: StaticPhpCliOutput,
    provider: ProviderPin,
) -> Result<RuntimeBuildLock, ProviderOutputError> {
    let recipe_sha256 = recipe
        .sha256()
        .map_err(ProviderOutputError::RecipeIdentity)?;
    if output.recipe_sha256 != recipe_sha256 {
        return Err(ProviderOutputError::RecipeMismatch);
    }
    if output.provider_version != provider.version()
        && output.provider_version != reviewed_upstream_version(provider.version())
    {
        return Err(ProviderOutputError::ProviderVersionMismatch {
            expected: provider.version().to_string(),
            found: output.provider_version,
        });
    }
    if output.php_version != recipe.php_version() {
        return Err(ProviderOutputError::PhpVersionMismatch {
            expected: recipe.php_version().to_string(),
            found: output.php_version,
        });
    }
    if output.target != *recipe.target() {
        return Err(ProviderOutputError::TargetMismatch {
            expected: recipe.target().triple().to_string(),
            found: output.target.triple().to_string(),
        });
    }

    let php_source = output
        .artifacts
        .iter()
        .find(|artifact| artifact.name() == "php-src")
        .ok_or(ProviderOutputError::MissingPhpSource)?;
    if php_source.kind() != ResolvedArtifactKind::Source {
        return Err(ProviderOutputError::PhpSourceNotSource);
    }

    RuntimeBuildLock::new_with_resolved_extensions(
        recipe,
        provider,
        output.resolved_extensions,
        output.artifacts,
    )
    .map_err(ProviderOutputError::BuildLock)
}

/// The php-src files the build pipeline patches, relative to the source root.
const PATCHED_PHP_SOURCES: [&str; 12] = [
    "configure.ac",
    "build/php.m4",
    "main/main.c",
    "TSRM/TSRM.h",
    "ext/ffi/ffi.c",
    "ext/opcache/ZendAccelerator.c",
    "ext/standard/php_fopen_wrapper.c",
    "ext/standard/proc_open.c",
    "ext/standard/info.c",
    "ext/sqlite3/sqlite3.c",
    "ext/pdo_sqlite/pdo_sqlite.c",
    "ext/readline/readline_cli.c",
];

/// The digest over every patched php-src file under `source_root`, each named
/// with its SHA-256, or `ABSENT` when `file_sha256` finds no file there.
pub(crate) fn patched_files_sha256<E>(
    source_root: &Path,
    mut file_sha256: impl FnMut(&Path) -> Result<Option<String>, E>,
) -> Result<String, E> {
    let mut digest_input = Vec::new();
    for relative in PATCHED_PHP_SOURCES {
        let path = relative
            .split('/')
            .fold(source_root.to_path_buf(), |path, component| {
                path.join(component)
            });
        let digest = file_sha256(&path)?;
        writeln!(
            digest_input,
            "{relative}\t{}",
            digest.as_deref().unwrap_or("ABSENT")
        )
        .expect("writing to Vec cannot fail");
    }
    Ok(format!("{:x}", Sha256::digest(digest_input)))
}

fn reviewed_upstream_version(version: &str) -> &str {
    version
        .split_once('+')
        .map_or(version, |(upstream, _)| upstream)
}

#[cfg(test)]
mod tests {
    use super::reviewed_upstream_version;

    #[test]
    fn reviewed_provider_build_metadata_is_not_required_from_upstream_output() {
        assert_eq!(
            reviewed_upstream_version("3.0.0-alpha1+ripht.1"),
            "3.0.0-alpha1"
        );
        assert_eq!(reviewed_upstream_version("3.0.0-alpha1"), "3.0.0-alpha1");
    }
}
