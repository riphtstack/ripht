//! The temporary directory shared by the `ripht-build` integration tests.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;

/// A temporary directory removed on drop, even after it held read-only content.
///
/// A published generation is read-only, so a plain removal fails on it. Drop
/// restores owner access to the whole tree, removes it, and panics with the path
/// when that fails, or reports it on stderr when the thread is already panicking.
pub struct TestDirectory(PathBuf);

impl TestDirectory {
    /// A new directory under the system temporary directory, named after `label`.
    pub fn new(label: &str) -> Self {
        let directory = tempfile::Builder::new()
            .prefix(&format!("ripht-build-{label}-"))
            .tempdir()
            .unwrap();

        Self(directory.keep())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let Err(error) = make_tree_writable(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
        else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if thread::panicking() {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

/// Gives the owner read, write and search access to `path` and everything under
/// it, leaving symlinks and their targets alone.
pub fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    }

    Ok(())
}
