use std::path::{Path, PathBuf};

use crate::{DiscoveryError, ProjectDescriptor};

const COMPOSER_FILE: &str = "composer.json";

/// A canonical directory containing a Composer project.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProjectRoot(PathBuf);

impl ProjectRoot {
    /// Resolves and validates a project directory.
    pub fn try_from_path(path: &Path) -> Result<Self, DiscoveryError> {
        resolve_directory(path, DirectoryKind::Project).map(Self)
    }

    /// Returns the canonical project path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// A Composer project immediately below an unresolved search directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCandidate {
    root: ProjectRoot,
    composer: PathBuf,
}

/// A Composer manifest located while walking a canonical ancestor chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerLocation {
    root: ProjectRoot,
    path: PathBuf,
}

impl ComposerLocation {
    /// Returns the canonical directory containing the manifest path.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the manifest path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Which filesystem fact qualifies a Composer manifest during an ancestor walk.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ComposerManifestMatch {
    /// Select only a regular file, following symlinks.
    File,
    /// Select the first existing filesystem entry, following symlinks.
    ExistingPath,
}

impl ProjectCandidate {
    /// Returns the candidate's canonical root.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the candidate's canonical Composer manifest path.
    pub fn composer_path(&self) -> &Path {
        &self.composer
    }
}

/// How a project was selected by discovery.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ProjectSelection {
    /// A non-empty caller path selected this ancestor chain.
    Explicit,
    /// The caller's current directory selected this ancestor chain.
    Ancestor,
    /// No project was selected.
    None,
}

/// The result of a project search, including a successful no-project state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectDiscovery {
    current_directory: PathBuf,
    search_directory: PathBuf,
    project: Option<ProjectDescriptor>,
    selection: ProjectSelection,
    candidates: Vec<ProjectCandidate>,
}

impl ProjectDiscovery {
    /// Returns the canonical current directory supplied to discovery.
    pub fn current_directory(&self) -> &Path {
        &self.current_directory
    }

    /// Returns the canonical directory where the ancestor search started.
    pub fn search_directory(&self) -> &Path {
        &self.search_directory
    }

    /// Returns the selected project descriptor.
    pub fn project(&self) -> Option<&ProjectDescriptor> {
        self.project.as_ref()
    }

    /// Returns how the project search selected its result.
    pub fn selection(&self) -> ProjectSelection {
        self.selection
    }

    /// Returns sorted immediate-child project candidates when no project was selected.
    pub fn candidates(&self) -> &[ProjectCandidate] {
        &self.candidates
    }

    /// Moves the selected descriptor out without repeating discovery.
    pub fn into_project(self) -> Option<ProjectDescriptor> {
        self.project
    }
}

/// Searches a current directory or caller-supplied path for a Composer project.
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

/// Locates the first matching `composer.json` in a directory's ancestor chain.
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
