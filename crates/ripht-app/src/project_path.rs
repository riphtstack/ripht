//! Project paths paired with both their original declared form and resolved
//! absolute path.

use std::path::{Component, Path, PathBuf};

/// A path inside a PHP project, keeping both its declared relative form and
/// its resolved absolute path.
///
/// Keeping both forms lets tools display human-readable paths like
/// `public/index.php` or `src/` while handing absolute paths to filesystem or
/// PHP execution APIs.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProjectPath {
    declared: PathBuf,
    absolute: PathBuf,
}

impl ProjectPath {
    pub(crate) fn from_declared(root: &Path, declared: impl Into<PathBuf>) -> Self {
        let declared = declared.into();
        let path = if declared.is_absolute() {
            normalize_path(&declared)
        } else {
            normalize_path(&root.join(&declared))
        };

        Self::resolved(declared, path)
    }

    pub(crate) fn resolved(declared: PathBuf, absolute: PathBuf) -> Self {
        Self { declared, absolute }
    }

    /// Returns the path as written in `composer.json` or relative to the
    /// project root (for example, `src/` or `public/index.php`).
    pub fn declared(&self) -> &Path {
        &self.declared
    }

    /// Returns the resolved absolute path on disk.
    ///
    /// Autoload paths from `composer.json` are normalized lexically without
    /// touching the filesystem, so they may point to directories that do not
    /// exist yet or outside the project root. Discovered entrypoints
    /// ([`ConsoleEntrypoint`](crate::ConsoleEntrypoint),
    /// [`WebEntrypoint`](crate::WebEntrypoint)) are canonicalized at discovery
    /// time.
    pub fn absolute(&self) -> &Path {
        &self.absolute
    }
}

impl AsRef<Path> for ProjectPath {
    fn as_ref(&self) -> &Path {
        self.absolute()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }

    normalized
}
