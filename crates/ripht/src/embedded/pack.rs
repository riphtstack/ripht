//! Packing an application from a build script.

use std::env;
use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::Path;

use ripht_build::{ApplicationBundleBuilder, ApplicationBundleError};

use super::LIMITS;

/// Puts the application in `dir` inside the executable being built.
///
/// Call it from `build.rs`, and pass [`include_app!`](crate::include_app) to
/// `App::embedded` in the program. Cargo runs the build script again whenever a
/// file under `dir` changes. The build script needs `ripht` with the `build`
/// feature alone, which links no PHP:
///
/// ```toml
/// [build-dependencies]
/// ripht = { version = "<latest>", default-features = false, features = ["build"] }
/// ```
///
/// ```no_run
/// // build.rs
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     ripht::build::embed_app("hello", "public/index.php")?;
///     Ok(())
/// }
/// ```
///
/// `dir` is relative to the package and holds a `composer.json`. `entrypoint`
/// is a file in it that must exist. Requests run the web and console
/// entrypoints that `App::discover` finds in the embedded files.
///
/// Everything in `dir` is embedded except `vendor/bin`, and anyone with the
/// executable can read it: leave out `.env` files, keys, `.git` and development
/// dependencies.
///
/// # Errors
///
/// Fails when `composer.json` or `entrypoint` is missing, when `dir` holds a
/// symlink, a file with several hard links, a non-ASCII name or a path too long
/// for a tar header (255 bytes at most), and past 100,000 entries, 256 MiB in
/// one file or 2 GiB in all. The error names the path and the reason.
///
/// # Panics
///
/// Panics outside a build script, where Cargo sets no `OUT_DIR`.
pub fn embed_app(dir: impl AsRef<Path>, entrypoint: &str) -> Result<(), ApplicationBundleError> {
    let dir = dir.as_ref();
    println!("cargo:rerun-if-changed={}", dir.display());

    let out_dir = env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR for a build script");

    pack(dir, entrypoint, Path::new(&out_dir))
}

/// Writes the files `include_app!` reads.
fn pack(dir: &Path, entrypoint: &str, out_dir: &Path) -> Result<(), ApplicationBundleError> {
    let composer = dir.join("composer.json");
    fs::metadata(&composer).map_err(|error| io_error("read", &composer, error))?;

    let archive = out_dir.join("ripht-app.bundle");
    let file = File::create(&archive).map_err(|error| io_error("create", &archive, error))?;
    let bundle = ApplicationBundleBuilder::new(dir, entrypoint, LIMITS)
        .exclude("vendor/bin")
        .write_to(BufWriter::new(file))?;

    let id = out_dir.join("ripht-app.id");
    fs::write(&id, bundle.id().as_str()).map_err(|error| io_error("write", &id, error))
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> ApplicationBundleError {
    ApplicationBundleError::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use ripht_build::ApplicationCache;
    use tempfile::TempDir;

    use super::*;

    fn application() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("public")).unwrap();
        fs::create_dir_all(dir.path().join("vendor/bin")).unwrap();
        fs::write(dir.path().join("composer.json"), "{}").unwrap();
        fs::write(dir.path().join("public/index.php"), "<?php").unwrap();
        fs::write(dir.path().join("vendor/autoload.php"), "<?php").unwrap();
        symlink("../autoload.php", dir.path().join("vendor/bin/tool")).unwrap();
        dir
    }

    fn refusal(dir: &TempDir, entrypoint: &str) -> String {
        let out_dir = tempfile::tempdir().unwrap();
        let error = pack(dir.path(), entrypoint, out_dir.path()).unwrap_err();

        assert!(!out_dir.path().join("ripht-app.id").exists());
        error.to_string()
    }

    #[test]
    fn everything_but_the_vendor_scripts_is_packed() {
        let dir = application();
        let out_dir = tempfile::tempdir().unwrap();
        pack(dir.path(), "public/index.php", out_dir.path()).unwrap();

        let archive = File::open(out_dir.path().join("ripht-app.bundle")).unwrap();
        let unpacked = ApplicationCache::open(out_dir.path().join("cache"), LIMITS)
            .unwrap()
            .extract(archive)
            .unwrap();

        assert_eq!(
            fs::read_to_string(out_dir.path().join("ripht-app.id")).unwrap(),
            unpacked.id().as_str()
        );
        assert!(unpacked.root().join("composer.json").is_file());
        assert!(unpacked.root().join("vendor/autoload.php").is_file());
        assert!(!unpacked.root().join("vendor/bin").exists());
    }

    #[test]
    fn a_refused_application_names_the_path_and_the_reason() {
        let dir = application();
        assert!(refusal(&dir, "public/missing.php").contains("\"public/missing.php\""));

        symlink("index.php", dir.path().join("public/alias.php")).unwrap();
        assert_eq!(
            refusal(&dir, "public/index.php"),
            "unsupported symbolic link at \"public/alias.php\""
        );

        let composer = dir.path().join("composer.json");
        fs::remove_file(&composer).unwrap();
        let message = refusal(&dir, "public/index.php");
        assert!(
            message.contains(&composer.display().to_string()),
            "{message}"
        );
    }
}
