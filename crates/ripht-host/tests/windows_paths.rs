//! A message names a path as Windows shows it, without the `\\?\` that
//! [`std::fs::canonicalize`] puts in front.

#![cfg(all(windows, feature = "http"))]

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ripht_host::{ResolverConfig, RuntimeError, ServeResolver};

fn assert_names(error: impl Error, path: &Path) {
    let message = error.to_string();
    let shown = dunce::simplified(path).to_str().expect("a UTF-8 path");

    assert!(!message.contains(r"\\?\"), "{message}");
    assert!(message.contains(shown), "{message} does not name {shown}");
}

#[test]
fn a_resolver_error_names_a_windows_path() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("canonical root");
    let public = root.join("public");
    let refused = |config: &ResolverConfig| {
        ServeResolver::new(&root, config)
            .err()
            .expect("a refused application")
    };

    fs::write(&public, "a file").expect("public");
    assert_names(refused(&ResolverConfig::default()), &public);

    fs::remove_file(&public).expect("remove public");
    fs::create_dir(&public).expect("public");
    fs::write(root.join("index.php"), "<?php").expect("index.php");
    let mut outside = ResolverConfig::default();
    outside.front_controller = "index.php".into();
    assert_names(refused(&outside), &public);
}

#[test]
fn a_worker_error_names_a_windows_path() {
    let worker = PathBuf::from(r"\\?\C:\builds\worker.exe");
    let app = PathBuf::from(r"\\?\C:\app");
    let not_started = || RuntimeError::WorkerNotStarted {
        program: worker.clone(),
        missing_dir: Some(app.clone()),
        source: io::Error::other("refused"),
    };

    assert_names(not_started(), &worker);
    assert_names(not_started(), &app);
    assert_names(
        RuntimeError::WorkerExecutableChanged(worker.clone()),
        &worker,
    );
}

#[cfg(feature = "php-build")]
#[test]
fn a_build_error_names_a_windows_path() {
    use ripht_host::PhpBuild;

    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("canonical root");
    let file = root.join("file");
    fs::write(&file, "").expect("file");

    assert_names(PhpBuild::open(&file).expect_err("a file"), &file);
    assert_names(
        PhpBuild::open(&root).expect_err("an empty directory"),
        &root.join("ripht-runtime.json"),
    );
}
