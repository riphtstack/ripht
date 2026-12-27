//! The open directory that holds the current entry.

use std::io;

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;

/// The directories from the root down to the current entry, kept open.
///
/// Entries arrive grouped by directory, and without `openat2` a path under a
/// [`Dir`] costs one open for each component.
pub(super) struct ParentDirectory<'a> {
    root: &'a Dir,
    open: Vec<(String, Dir)>,
}

impl<'a> ParentDirectory<'a> {
    pub(super) fn under(root: &'a Dir) -> Self {
        Self {
            root,
            open: Vec::new(),
        }
    }

    /// The directory that holds `path`, and the name `path` has in it.
    pub(super) fn of<'path>(&mut self, path: &'path str) -> io::Result<(&Dir, &'path str)> {
        let Some((parent, name)) = path.rsplit_once('/') else {
            return Ok((self.root, path));
        };
        let shared = self
            .open
            .iter()
            .zip(parent.split('/'))
            .take_while(|((open, _), component)| open == component)
            .count();

        self.open.truncate(shared);

        for component in parent.split('/').skip(shared) {
            let directory = self.deepest().open_dir_nofollow(component)?;

            self.open.push((component.to_owned(), directory));
        }

        Ok((self.deepest(), name))
    }

    fn deepest(&self) -> &Dir {
        self.open
            .last()
            .map_or(self.root, |(_, directory)| directory)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use cap_std::ambient_authority;

    use super::*;

    #[test]
    fn a_symlinked_parent_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        fs::create_dir(scratch.path().join("real")).unwrap();
        symlink("real", scratch.path().join("alias")).unwrap();
        let root = Dir::open_ambient_dir(scratch.path(), ambient_authority()).unwrap();
        let mut parents = ParentDirectory::under(&root);

        assert!(parents.of("real/file").is_ok());
        assert!(parents.of("alias/file").is_err());
    }
}
