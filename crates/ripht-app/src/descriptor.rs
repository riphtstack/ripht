//! Immutable project snapshot produced by Composer discovery.

use std::path::PathBuf;

use crate::DiscoveryError;
use crate::composer::ComposerProject;
use crate::entrypoint::{EntrypointPolicy, Entrypoints, discover_from_root};
use crate::fingerprint::DiscoveryFingerprint;
use crate::project::ProjectRoot;

/// Immutable metadata captured from a Composer project on disk.
///
/// Produced by [`App::discover`](crate::App::discover) and
/// [`discover_from`](crate::discover_from), a `ProjectDescriptor` bundles:
/// - the canonical project root directory ([`root`](Self::root)),
/// - parsed `composer.json` autoload maps and dependencies
///   ([`composer`](Self::composer)),
/// - auto-detected web and console PHP entrypoints
///   ([`entrypoints`](Self::entrypoints)), and
/// - a content fingerprint that changes when `composer.json` or an entrypoint
///   script changes ([`fingerprint`](Self::fingerprint)).
///
/// Entrypoint paths reflect the filesystem at discovery time. If files on disk
/// may change between discovery and execution (for example, during local
/// development), re-validate the path before executing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectDescriptor {
    root: ProjectRoot,
    composer: ComposerProject,
    entrypoints: Entrypoints,
    fingerprint: DiscoveryFingerprint,
}

impl ProjectDescriptor {
    pub(crate) fn read(root: ProjectRoot, composer: PathBuf) -> Result<Self, DiscoveryError> {
        let (composer, bytes) = ComposerProject::read(root.path(), composer)?;
        let entrypoints = discover_from_root(root.path(), &EntrypointPolicy::default());
        let fingerprint = DiscoveryFingerprint::calculate(&bytes, root.path(), &entrypoints);

        Ok(Self {
            root,
            composer,
            entrypoints,
            fingerprint,
        })
    }

    /// Returns the canonical directory containing `composer.json`.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the parsed `composer.json` metadata, including autoload rules
    /// and package requirements.
    pub fn composer(&self) -> &ComposerProject {
        &self.composer
    }

    /// Returns the console script and web front controller discovered under
    /// the project root using the default [`EntrypointPolicy`].
    pub fn entrypoints(&self) -> &Entrypoints {
        &self.entrypoints
    }

    /// Returns the SHA-256 fingerprint of `composer.json` and the discovered
    /// entrypoints.
    ///
    /// Because the digest excludes the absolute directory path, identical
    /// checkouts in different locations have the same fingerprint.
    pub fn fingerprint(&self) -> &DiscoveryFingerprint {
        &self.fingerprint
    }
}
