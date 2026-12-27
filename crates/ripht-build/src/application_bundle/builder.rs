//! Building an application bundle from a directory.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;

use ripht_runtime_manifest::PhpExtensionName;

use super::error::ApplicationBundleError;
use super::{ApplicationBundle, ApplicationBundleLimits};

/// The plain-data description of one application bundle.
///
/// It names a directory, the entrypoint inside it, and the PHP extensions the
/// application requires. Nothing is read until [`write_to`] runs.
///
/// [`write_to`]: ApplicationBundleBuilder::write_to
#[derive(Clone, Debug)]
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only `write_to` reads the tree fields")
)]
pub struct ApplicationBundleBuilder {
    root: PathBuf,
    entrypoint: String,
    php_extensions: BTreeSet<PhpExtensionName>,
    excluded: Vec<String>,
    limits: ApplicationBundleLimits,
}

impl ApplicationBundleBuilder {
    /// Describes a bundle of the tree at `root`.
    ///
    /// `entrypoint` is the `/`-separated relative path of the regular file that
    /// starts the application, for example `public/index.php`.
    pub fn new(
        root: impl Into<PathBuf>,
        entrypoint: impl Into<String>,
        limits: ApplicationBundleLimits,
    ) -> Self {
        Self {
            root: root.into(),
            entrypoint: entrypoint.into(),
            php_extensions: BTreeSet::new(),
            excluded: Vec::new(),
            limits,
        }
    }

    /// Adds PHP extensions the application requires.
    #[must_use]
    pub fn php_extensions(mut self, names: impl IntoIterator<Item = PhpExtensionName>) -> Self {
        self.php_extensions.extend(names);

        self
    }

    /// Leaves `path` and everything under it out of the bundle.
    ///
    /// `path` is `/`-separated and relative to the root. Nothing under it is
    /// read, so it may hold entries a bundle refuses. A path the tree does not
    /// have is ignored.
    #[must_use]
    pub fn exclude(mut self, path: impl Into<String>) -> Self {
        self.excluded.push(path.into());

        self
    }

    /// Writes the bundle archive to `out` and returns its identity and manifest.
    ///
    /// The archive is streamed. Refusals found while scanning the tree write
    /// nothing to `out`. After a `TreeChanged` refusal, or an I/O error while
    /// reading the tree or writing `out`, `out` holds a partial archive that is
    /// not a valid bundle: discard it.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::InvalidEntrypoint`] or
    /// [`ApplicationBundleError::EntrypointMissing`] when the entrypoint is not
    /// a regular file in the tree, and [`ApplicationBundleError::Tree`] for
    /// every refusal of the tree itself: unsupported entry kinds, hostile or
    /// non-ASCII names, paths that do not fit the ustar name and prefix fields,
    /// a file at the reserved manifest path, exceeded limits, and a tree that
    /// changed while it was read.
    #[cfg(unix)]
    pub fn write_to<W: Write>(&self, out: W) -> Result<ApplicationBundle, ApplicationBundleError> {
        use crate::tree_identity::{LeadingMember, ScannedTree, validate_file_path};

        use super::id::ApplicationBundleId;
        use super::manifest::{APPLICATION_MANIFEST_MEMBER, ApplicationManifest};

        let entrypoint = validate_file_path(&self.entrypoint).map_err(|source| {
            ApplicationBundleError::InvalidEntrypoint {
                entrypoint: self.entrypoint.clone(),
                source,
            }
        })?;
        let tree = ScannedTree::open(&self.root, &self.excluded, &self.limits.tree_limits())?;

        if !tree.contains_file(&entrypoint) {
            return Err(ApplicationBundleError::EntrypointMissing { entrypoint });
        }

        let manifest = ApplicationManifest::new(
            tree.tree_sha256().to_owned(),
            tree.files(),
            entrypoint,
            self.php_extensions.clone(),
        );
        let bytes = manifest.to_canonical_bytes()?;
        let identity = tree.write_archive(
            &LeadingMember {
                name: APPLICATION_MANIFEST_MEMBER,
                bytes: &bytes,
            },
            out,
        )?;

        Ok(ApplicationBundle::new(
            ApplicationBundleId::from_digest(identity.tar_sha256),
            manifest,
        ))
    }

    /// Writes the bundle archive to `out` and returns its identity and manifest.
    ///
    /// # Errors
    ///
    /// Always returns [`ApplicationBundleError::UnsupportedPlatform`]; bundles
    /// require a Unix platform.
    #[cfg(not(unix))]
    pub fn write_to<W: Write>(&self, _out: W) -> Result<ApplicationBundle, ApplicationBundleError> {
        Err(ApplicationBundleError::UnsupportedPlatform)
    }
}
