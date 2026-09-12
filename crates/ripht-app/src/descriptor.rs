use std::path::PathBuf;

use crate::DiscoveryError;
use crate::composer::ComposerProject;
use crate::entrypoint::{EntrypointPolicy, Entrypoints, discover_from_root};
use crate::fingerprint::DiscoveryFingerprint;
use crate::project::ProjectRoot;

/// An immutable snapshot of metadata discovered from a Composer project.
///
/// Resolved entrypoint targets describe the filesystem at discovery time.
/// Hosts executing mutable declared paths must validate them again at use time.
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

    /// Returns the canonical project root.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the parsed Composer project.
    pub fn composer(&self) -> &ComposerProject {
        &self.composer
    }

    /// Returns structurally discovered PHP entrypoints.
    pub fn entrypoints(&self) -> &Entrypoints {
        &self.entrypoints
    }

    /// Returns the location-independent fingerprint of discovery content.
    pub fn fingerprint(&self) -> &DiscoveryFingerprint {
        &self.fingerprint
    }
}
