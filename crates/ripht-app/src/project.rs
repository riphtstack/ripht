//! Locating a Composer project by walking up ancestor directories.

use std::path::{Path, PathBuf};

use crate::{DiscoveryError, Project};

pub(crate) const COMPOSER_FILE: &str = "composer.json";

/// The directory that serves as a PHP project's root.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProjectRoot {
    canonical: PathBuf,
    declared: PathBuf,
}

impl ProjectRoot {
    /// Canonicalizes `path` and verifies that it points to an existing directory.
    pub(crate) fn try_from_path(path: &Path) -> Result<Self, DiscoveryError> {
        Ok(Self::reached_by(path, resolve_directory(path)?))
    }

    /// The directory `canonical`, which is `path` or above it.
    fn reached_by(path: &Path, canonical: PathBuf) -> Self {
        let declared = std::path::absolute(path).ok().and_then(|path| {
            path.ancestors()
                .find(|path| path.canonicalize().is_ok_and(|path| path == canonical))
                .map(Path::to_path_buf)
        });

        Self {
            declared: declared.unwrap_or_else(|| canonical.clone()),
            canonical,
        }
    }

    /// Returns the canonical directory path.
    pub fn path(&self) -> &Path {
        &self.canonical
    }

    /// Returns the absolute directory path as it was given, with its links.
    ///
    /// A deployment that points a link such as `current` at a new release
    /// moves what this path names, and not [`path`](Self::path).
    pub fn declared(&self) -> &Path {
        &self.declared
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
pub(crate) fn read_project_from(directory: &Path) -> Result<Project, DiscoveryError> {
    let canonical = resolve_directory(directory)?;
    let location = locate_from_canonical(directory, &canonical)
        .ok_or(DiscoveryError::ProjectNotFound { path: canonical })?;

    Project::read(location.root, location.path)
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
    let canonical = resolve_directory(directory)?;

    Ok(locate_from_canonical(directory, &canonical))
}

/// Walks up from `canonical`, which `directory` names.
fn locate_from_canonical(directory: &Path, canonical: &Path) -> Option<ComposerLocation> {
    canonical.ancestors().find_map(|root| {
        let path = root.join(COMPOSER_FILE);

        path.is_file().then(|| ComposerLocation {
            root: ProjectRoot::reached_by(directory, root.to_path_buf()),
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
