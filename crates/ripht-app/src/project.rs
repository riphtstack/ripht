//! Locating a Composer project by walking up ancestor directories and
//! listing nearby projects when none is found.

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
        resolve_directory(path, DirectoryKind::Project).map(Self)
    }

    /// Returns the canonical directory path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// A Composer project found one directory below a search directory that had
/// no `composer.json` of its own.
///
/// Returned by [`ProjectDiscovery::candidates`] so CLI tools can suggest
/// nearby projects (for example, when someone runs a command from a workspace
/// folder holding several apps).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCandidate {
    root: ProjectRoot,
    composer: PathBuf,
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

/// Controls what counts as a matching `composer.json` during
/// [`locate_composer_from`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ComposerManifestMatch {
    /// Match only a regular file (following symlinks). Directories named
    /// `composer.json` are skipped.
    File,
    /// Match the first existing filesystem entry named `composer.json`
    /// (following symlinks), even if it is not a regular file.
    ExistingPath,
}

impl ProjectCandidate {
    /// Returns the candidate project's canonical root directory.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the canonical path to the candidate's `composer.json`.
    pub fn composer_path(&self) -> &Path {
        &self.composer
    }
}

/// Explains how [`discover_from`] chose its result.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ProjectSelection {
    /// Found by walking up from an explicit path passed to [`discover_from`].
    Explicit,
    /// Found by walking up from the caller's working directory.
    Ancestor,
    /// No `composer.json` was found at or above the search directory; check
    /// [`ProjectDiscovery::candidates`] for projects in immediate subdirectories.
    None,
}

/// Outcome of searching for a Composer project with [`discover_from`].
///
/// Unlike [`App::discover`](crate::App::discover), `ProjectDiscovery` treats
/// "no project found" as a normal result (`selection() == ProjectSelection::None`)
/// and populates [`candidates`](Self::candidates) with any Composer projects
/// found in immediate subdirectories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectDiscovery {
    current_directory: PathBuf,
    search_directory: PathBuf,
    project: Option<ProjectDescriptor>,
    selection: ProjectSelection,
    candidates: Vec<ProjectCandidate>,
}

impl ProjectDiscovery {
    /// Returns the canonical working directory passed to [`discover_from`].
    pub fn current_directory(&self) -> &Path {
        &self.current_directory
    }

    /// Returns the canonical directory where the upward search for
    /// `composer.json` started.
    pub fn search_directory(&self) -> &Path {
        &self.search_directory
    }

    /// Returns the discovered project metadata, or `None` if no `composer.json`
    /// existed in the search directory or its ancestors.
    pub fn project(&self) -> Option<&ProjectDescriptor> {
        self.project.as_ref()
    }

    /// Returns whether a project was found from an explicit path, from the
    /// working directory's ancestors, or not at all.
    pub fn selection(&self) -> ProjectSelection {
        self.selection
    }

    /// Returns immediate subdirectories that contain a `composer.json`, sorted
    /// by path. Empty when a project was already selected.
    pub fn candidates(&self) -> &[ProjectCandidate] {
        &self.candidates
    }

    /// Consumes this discovery result and returns the [`ProjectDescriptor`]
    /// without re-reading disk.
    pub fn into_project(self) -> Option<ProjectDescriptor> {
        self.project
    }
}

/// Searches for a Composer project starting from `input` (resolved relative to
/// `current_directory`), or from `current_directory` when `input` is `None` or
/// blank.
///
/// Walks upward through parent directories until it finds a `composer.json`
/// file. If none exists, returns a [`ProjectDiscovery`] with
/// [`ProjectSelection::None`] and any Composer projects found in immediate
/// child directories.
///
/// # Errors
///
/// Returns a [`DiscoveryError`] if either directory cannot be resolved or is
/// not a directory, if a path contains a NUL byte, or if a found
/// `composer.json` cannot be read or parsed as JSON.
pub fn discover_from(
    current_directory: &Path,
    input: Option<&Path>,
) -> Result<ProjectDiscovery, DiscoveryError> {
    let current_directory = resolve_directory(current_directory, DirectoryKind::Current)?;
    let explicit = input.is_some_and(nonempty_path);
    let search_directory = match input.filter(|path| nonempty_path(path)) {
        Some(path) => {
            reject_nul(path)?;

            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                current_directory.join(path)
            };

            resolve_directory(&path, DirectoryKind::Project)?
        }
        None => current_directory.clone(),
    };

    discover_canonical(current_directory, search_directory, explicit)
}

pub(crate) fn discover_absolute(path: &Path) -> Result<ProjectDiscovery, DiscoveryError> {
    let search_directory = resolve_directory(path, DirectoryKind::Project)?;

    discover_canonical(search_directory.clone(), search_directory, true)
}

fn discover_canonical(
    current_directory: PathBuf,
    search_directory: PathBuf,
    explicit: bool,
) -> Result<ProjectDiscovery, DiscoveryError> {
    if let Some(location) = locate_from_canonical(&search_directory, ComposerManifestMatch::File) {
        let project = ProjectDescriptor::read(location.root, location.path)?;

        return Ok(ProjectDiscovery {
            current_directory,
            search_directory,
            project: Some(project),
            selection: if explicit {
                ProjectSelection::Explicit
            } else {
                ProjectSelection::Ancestor
            },
            candidates: Vec::new(),
        });
    }

    let candidates = nearby_candidates(&search_directory);

    Ok(ProjectDiscovery {
        current_directory,
        search_directory,
        project: None,
        selection: ProjectSelection::None,
        candidates,
    })
}

/// Walks upward from `directory` and returns the first `composer.json`
/// matching `manifest_match`, without parsing the file.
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
pub fn locate_composer_from(
    directory: &Path,
    manifest_match: ComposerManifestMatch,
) -> Result<Option<ComposerLocation>, DiscoveryError> {
    let directory = resolve_directory(directory, DirectoryKind::Project)?;

    Ok(locate_from_canonical(&directory, manifest_match))
}

fn locate_from_canonical(
    directory: &Path,
    manifest_match: ComposerManifestMatch,
) -> Option<ComposerLocation> {
    let mut cursor = Some(directory);
    while let Some(root) = cursor {
        let path = root.join(COMPOSER_FILE);
        let matches = match manifest_match {
            ComposerManifestMatch::File => path.is_file(),
            ComposerManifestMatch::ExistingPath => path.exists(),
        };
        if matches {
            return Some(ComposerLocation {
                root: ProjectRoot(root.to_path_buf()),
                path,
            });
        }

        cursor = root.parent();
    }

    None
}

fn nearby_candidates(directory: &Path) -> Vec<ProjectCandidate> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut candidates = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let root = entry.path().canonicalize().ok()?;
            if !root.is_dir() {
                return None;
            }

            let composer = root.join(COMPOSER_FILE).canonicalize().ok()?;
            composer.is_file().then_some(ProjectCandidate {
                root: ProjectRoot(root),
                composer,
            })
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.root.cmp(&right.root));

    candidates
}

#[derive(Clone, Copy)]
enum DirectoryKind {
    Current,
    Project,
}

fn resolve_directory(path: &Path, kind: DirectoryKind) -> Result<PathBuf, DiscoveryError> {
    reject_nul(path)?;

    let resolved = path.canonicalize().map_err(|source| match kind {
        DirectoryKind::Current => DiscoveryError::ResolveCurrentDirectory {
            path: path.to_path_buf(),
            source,
        },
        DirectoryKind::Project => DiscoveryError::ResolveProjectPath {
            path: path.to_path_buf(),
            source,
        },
    })?;
    if !resolved.is_dir() {
        return Err(match kind {
            DirectoryKind::Current => {
                DiscoveryError::CurrentDirectoryNotDirectory { path: resolved }
            }
            DirectoryKind::Project => DiscoveryError::ProjectPathNotDirectory { path: resolved },
        });
    }

    Ok(resolved)
}

fn reject_nul(path: &Path) -> Result<(), DiscoveryError> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(DiscoveryError::PathContainsNul {
            path: path.to_path_buf(),
        });
    }

    Ok(())
}

fn nonempty_path(path: &Path) -> bool {
    path.to_str().is_none_or(|path| !path.trim().is_empty())
}
