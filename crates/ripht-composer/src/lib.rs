//! The [Composer](https://getcomposer.org) that Ripht carries: one `composer.phar`, written to a
//! directory you name.
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! use std::path::Path;
//!
//! let phar = ripht_composer::ensure_phar(Path::new("/var/lib/cedar/composer"))?;
//! println!("Composer {} is at {}", ripht_composer::VERSION, phar.display());
//! # Ok(())
//! # }
//! ```

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// The version of the Composer in this crate.
pub const VERSION: &str = "2.11.4";

const SHA256: &str = "564e8ef1c09f08d3e3244b652e61379ee5153a8ea014debce0490ac9f81ec8de";

static PHAR: &[u8] = include_bytes!("../composer.phar");

/// Returns `composer.phar` under `dir`, written first when it is missing or differs.
///
/// The file sits in a subdirectory named for its version and checksum, so programs that carry
/// different versions can share `dir`. A read-only `dir` works once it holds the file. Several
/// processes and threads may call this at once.
///
/// Pass a directory that only its owner can write: anyone else who can write there can change the
/// file after this returns.
///
/// # Errors
///
/// Fails when the file has to be written and `dir` does not allow it.
pub fn ensure_phar(dir: &Path) -> io::Result<PathBuf> {
    let version_dir = dir.join(format!("{VERSION}-{}", &SHA256[..12]));
    let phar = version_dir.join("composer.phar");
    if holds_phar(&phar) {
        return Ok(phar);
    }

    fs::create_dir_all(&version_dir)?;
    let staging = TempDir::new_in(&version_dir)?;
    let staged = staging.path().join("composer.phar");
    fs::write(&staged, PHAR)?;

    match fs::rename(&staged, &phar) {
        // Windows does not replace a file while it is open, as when another process just wrote it.
        Err(error) if !holds_phar(&phar) => Err(error),
        _ => Ok(phar),
    }
}

fn holds_phar(path: &Path) -> bool {
    fs::read(path).is_ok_and(|bytes| bytes == PHAR)
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Barrier;
    use std::thread;

    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn the_checksum_is_the_phars() {
        assert_eq!(format!("{:x}", Sha256::digest(PHAR)), SHA256);
    }

    #[test]
    fn the_version_is_the_phars() {
        let declared = format!("const VERSION = '{VERSION}';");

        assert!(
            PHAR.windows(declared.len())
                .any(|bytes| bytes == declared.as_bytes()),
            "composer.phar does not declare {declared}"
        );
    }

    #[test]
    fn the_license_expression_names_every_license_text() {
        let texts = include_str!("../LICENSES.txt");
        let named: BTreeSet<_> = texts
            .split(&format!("{}\n", "=".repeat(80)))
            .skip(1)
            .map(|section| section.lines().nth(1).unwrap())
            .collect();

        assert_eq!(
            named,
            BTreeSet::from_iter(env!("CARGO_PKG_LICENSE").split(" AND "))
        );
    }

    #[test]
    fn a_missing_phar_is_written() {
        let root = tempdir().unwrap();
        let dir = root.path().join("shared/composer");

        let phar = ensure_phar(&dir).unwrap();

        assert_eq!(
            phar,
            dir.join(format!("{VERSION}-{}/composer.phar", &SHA256[..12]))
        );
        assert!(fs::read(phar).unwrap() == PHAR);
    }

    #[test]
    fn a_changed_phar_is_written_again() {
        let dir = tempdir().unwrap();
        let phar = ensure_phar(dir.path()).unwrap();

        for changed in [&PHAR[..PHAR.len() - 1], b"<?php"] {
            fs::write(&phar, changed).unwrap();

            assert_eq!(ensure_phar(dir.path()).unwrap(), phar);
            assert!(fs::read(&phar).unwrap() == PHAR);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_has_the_changed_phar_open_keeps_its_bytes() {
        let dir = tempdir().unwrap();
        let phar = ensure_phar(dir.path()).unwrap();
        fs::write(&phar, "changed").unwrap();
        let open = fs::File::open(&phar).unwrap();

        ensure_phar(dir.path()).unwrap();

        assert_eq!(io::read_to_string(open).unwrap(), "changed");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_that_holds_the_phar_is_enough() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let phar = ensure_phar(dir.path()).unwrap();
        let version_dir = phar.parent().unwrap();
        fs::set_permissions(version_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let found = ensure_phar(dir.path());

        fs::set_permissions(version_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found.unwrap(), phar);
    }

    #[cfg(unix)]
    #[test]
    fn the_phar_has_the_permissions_of_any_new_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let phar = ensure_phar(dir.path()).unwrap();
        let new_file = dir.path().join("new");
        fs::write(&new_file, "").unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&phar), mode(&new_file));
    }

    #[test]
    fn twenty_threads_at_once_leave_one_whole_phar() {
        let dir = tempdir().unwrap();
        let start = Barrier::new(20);

        let phars: BTreeSet<_> = thread::scope(|scope| {
            let threads: Vec<_> = (0..20)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let phar = ensure_phar(dir.path()).unwrap();
                        assert!(fs::read(&phar).unwrap() == PHAR);
                        phar
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });

        assert_eq!(phars.len(), 1);
        let version_dir = phars.first().unwrap().parent().unwrap();
        assert_eq!(fs::read_dir(version_dir).unwrap().count(), 1);
    }
}
