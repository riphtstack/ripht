//! Locating a Composer project by walking up ancestor directories.

use std::path::{Path, PathBuf};

use crate::{DiscoveryError, ProjectDescriptor};

pub(crate) const COMPOSER_FILE: &str = "composer.json";

/// A canonicalized directory that serves as a PHP project's root.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProjectRoot(PathBuf);

impl ProjectRoot {
    /// Canonicalizes `path` and verifies that it points to an existing directory.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoveryError::PathContainsNul`],
    /// [`DiscoveryError::ResolveProjectPath`], or
    /// [`DiscoveryError::ProjectPathNotDirectory`] if `path` is invalid or does
    /// not refer to a directory.
    pub fn try_from_path(path: &Path) -> Result<Self, DiscoveryError> {
        resolve_directory(path).map(Self)
    }

    /// Returns the canonical directory path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// The directory and file path of a `composer.json` found during an ancestor
/// directory walk.
///
/// Returned by [`locate_composer_from`] and accepted by
/// [`parse_composer`](crate::parse_composer).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerLocation {
    root: ProjectRoot,
    path: PathBuf,
}

impl ComposerLocation {
    /// Returns the canonical directory containing `composer.json`.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the path to `composer.json`.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Reads the Composer project at or above `directory`.
pub(crate) fn read_project_from(directory: &Path) -> Result<ProjectDescriptor, DiscoveryError> {
    let directory = resolve_directory(directory)?;
    let location = locate_from_canonical(&directory)
        .ok_or(DiscoveryError::ProjectNotFound { path: directory })?;

    ProjectDescriptor::read(location.root, location.path)
}

/// Walks upward from `directory` and returns the first `composer.json` file,
/// without parsing it. A directory named `composer.json` is skipped.
///
/// Pass the returned [`ComposerLocation`] to [`parse_composer`](crate::parse_composer)
/// when you want to read the manifest.
///
/// # Errors
///
/// Returns [`DiscoveryError::PathContainsNul`],
/// [`DiscoveryError::ResolveProjectPath`], or
/// [`DiscoveryError::ProjectPathNotDirectory`] if `directory` is not an
/// existing directory.
pub fn locate_composer_from(directory: &Path) -> Result<Option<ComposerLocation>, DiscoveryError> {
    let directory = resolve_directory(directory)?;

    Ok(locate_from_canonical(&directory))
}

fn locate_from_canonical(directory: &Path) -> Option<ComposerLocation> {
    directory.ancestors().find_map(|root| {
        let path = root.join(COMPOSER_FILE);

        path.is_file().then(|| ComposerLocation {
            root: ProjectRoot(root.to_path_buf()),
            path,
        })
    })
}

fn resolve_directory(path: &Path) -> Result<PathBuf, DiscoveryError> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(DiscoveryError::PathContainsNul {
            path: path.to_path_buf(),
        });
    }

    let resolved = path
        .canonicalize()
        .map_err(|source| DiscoveryError::ResolveProjectPath {
            path: path.to_path_buf(),
            source,
        })?;
    if !resolved.is_dir() {
        return Err(DiscoveryError::ProjectPathNotDirectory { path: resolved });
    }

    Ok(resolved)
}
