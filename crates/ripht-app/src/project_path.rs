use std::path::{Component, Path, PathBuf};

/// The declared and absolute forms of an application path.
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

    /// Returns the path as declared in `composer.json` or under the application root.
    pub fn declared(&self) -> &Path {
        &self.declared
    }

    /// Returns the absolute path.
    ///
    /// Composer paths are lexically normalized and may name missing paths or
    /// locations outside the project. Entrypoints are canonical at discovery.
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
