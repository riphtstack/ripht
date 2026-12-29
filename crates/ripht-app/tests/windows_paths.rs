//! A message names a path as Windows shows it, without the `\\?\` that
//! [`std::fs::canonicalize`] puts in front.

#![cfg(windows)]

use std::error::Error;
use std::fs;
use std::path::Path;

use ripht_app::{ConfigBuilder, EnvVars, Project};

fn assert_names(error: impl Error, path: &Path) {
    let message = error.to_string();
    let shown = dunce::simplified(path).to_str().expect("a UTF-8 path");

    assert!(!message.contains(r"\\?\"), "{message}");
    assert!(message.contains(shown), "{message} does not name {shown}");
}

#[test]
fn a_discovery_error_names_a_windows_path() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("canonical root");
    let composer = root.join("composer.json");

    assert_names(Project::discover(&root).expect_err("no project"), &root);
    assert_names(Project::at(&root).expect_err("no project"), &composer);

    fs::write(&composer, "{").expect("composer.json");
    assert_names(Project::at(&root).expect_err("invalid JSON"), &composer);
    assert_names(Project::at(&composer).expect_err("a file"), &composer);
}

#[test]
fn a_config_error_names_a_windows_path() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("canonical root");
    let file = root.join("ripht.toml");
    let load = || ConfigBuilder::new(&root, &root).build();

    for refused in [
        "[serve",
        "serve = 1",
        "[serve]\nworker = 1",
        "[serve]\nworkers = 0",
        "[serve.trusted_proxies]\nnetworks = [\"10.0.0.0/8\"]",
        "[php.ini]\nmemory_limit = 1",
    ] {
        fs::write(&file, refused).expect("ripht.toml");

        assert_names(load().expect_err(refused), &file);
    }

    assert_names(
        ConfigBuilder::new(&file, &root)
            .build()
            .expect_err("the root is a file"),
        &file,
    );

    let missing = ConfigBuilder::new(&root, &root).config_file(Some("missing.toml".into()));
    assert_names(
        missing.build().expect_err("no such file"),
        &root.join("missing.toml"),
    );
}

#[test]
fn an_env_file_error_names_a_windows_path() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("canonical root");
    let file = root.join(".env");
    let read = || EnvVars::builder().dotenv_required(&file).build();

    assert_names(read().expect_err("no such file"), &file);

    for refused in ["NOT A NAME", "NAME=two words"] {
        fs::write(&file, refused).expect(".env");

        assert_names(read().expect_err(refused), &file);
    }

    fs::write(&file, "NAME=value").expect(".env");
    let env_vars = read().expect("env vars");
    assert_eq!(
        env_vars.sources()[0].name(),
        dunce::simplified(&file).to_str().expect("a UTF-8 path")
    );

    let directory = EnvVars::builder().dotenv(&root).build();
    assert_names(directory.expect_err("a directory"), &root);
}
