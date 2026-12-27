//! Packing a PHP application directory into a deterministic [`ApplicationBundle`].

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;

use ripht_runtime_manifest::PhpExtensionName;

use super::error::ApplicationBundleError;
use super::{ApplicationBundle, ApplicationBundleLimits};

/// Builder for packing a PHP application directory into a single deterministic
/// [`ApplicationBundle`] archive.
///
/// Holds the application root directory, relative PHP entrypoint (such as
/// `"public/index.php"`), required PHP extensions, and size limits. Nothing is
/// read from disk until [`Self::write_to`] is called.
///
/// # Example
///
/// ```rust
/// use std::fs;
/// use ripht_build::{ApplicationBundleBuilder, ApplicationBundleLimits};
/// use ripht_runtime_manifest::PhpExtensionName;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app_dir = tempfile::tempdir()?;
/// fs::create_dir_all(app_dir.path().join("public"))?;
/// fs::write(app_dir.path().join("public/index.php"), "<?php echo 'hello';\n")?;
///
/// let limits = ApplicationBundleLimits {
///     max_entries: 1_000,
///     max_depth: 16,
///     max_file_bytes: 1024 * 1024,
///     max_total_bytes: 16 * 1024 * 1024,
/// };
/// let builder = ApplicationBundleBuilder::new(app_dir.path(), "public/index.php", limits)
///     .php_extensions([PhpExtensionName::new("mbstring")?]);
///
/// #[cfg(unix)]
/// {
///     let mut archive = Vec::new();
///     let bundle = builder.write_to(&mut archive)?;
///     assert_eq!(bundle.manifest().entrypoint(), "public/index.php");
///     assert_eq!(bundle.manifest().file_count(), 1);
///     assert!(!archive.is_empty());
/// }
/// # Ok(())
/// # }
/// ```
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
    /// Creates a builder for packing the PHP application directory at `root`.
    ///
    /// `entrypoint` is the `/`-separated relative path to the PHP front
    /// controller inside `root`, for example `"public/index.php"`.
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

    /// Records PHP extensions that the application requires in the bundle's
    /// manifest.
    #[must_use]
    pub fn php_extensions(mut self, names: impl IntoIterator<Item = PhpExtensionName>) -> Self {
        self.php_extensions.extend(names);

        self
    }

    /// Leaves `path` and everything under it out of the bundle.
    ///
    /// `path` is `/`-separated and relative to the root, without a leading or
    /// trailing `/`. Nothing under it is read, so it may hold entries a bundle
    /// refuses. A path the tree does not have is ignored.
    #[must_use]
    pub fn exclude(mut self, path: impl Into<String>) -> Self {
        self.excluded.push(path.into());

        self
    }

    /// Streams the deterministic bundle archive to `out` and returns the
    /// resulting [`ApplicationBundle`] identity and manifest.
    ///
    /// Validation errors found while scanning the directory write nothing to
    /// `out`. If a file changes mid-pack (`TreeChanged`) or an I/O error occurs
    /// mid-stream, discard the partial bytes written to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::InvalidEntrypoint`] or
    /// [`ApplicationBundleError::EntrypointMissing`] if `entrypoint` is invalid
    /// or missing, and [`ApplicationBundleError::Tree`] for symlinks, hard
    /// links, non-ASCII names, paths too long for ustar, a reserved
    /// `ripht-bundle.json` file in the tree, an invalid excluded path, exceeded
    /// limits, or concurrent edits.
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
        for path in &self.excluded {
            validate_file_path(path)?;
        }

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
