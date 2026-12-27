#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ripht::app::{ApplicationBundleError, EmbeddedApp, EmbeddedAppError};
use ripht::{App, Error};
use ripht_build::{ApplicationBundleBuilder, ApplicationBundleLimits};
use tempfile::TempDir;

const LIMITS: ApplicationBundleLimits = ApplicationBundleLimits {
    max_entries: 100,
    max_depth: 8,
    max_file_bytes: 1 << 20,
    max_total_bytes: 1 << 20,
};

/// An app embedded from a directory that no longer exists.
struct Fixture {
    cache: TempDir,
    archive: &'static [u8],
    id: &'static str,
}

impl Fixture {
    fn new() -> Self {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("public")).unwrap();
        fs::write(source.path().join("composer.json"), "{}").unwrap();
        fs::write(
            source.path().join("public/index.php"),
            "<?php echo $_GET['name'], '|', __DIR__, '|', realpath(__FILE__);",
        )
        .unwrap();
        let mut archive = Vec::new();
        let bundle = ApplicationBundleBuilder::new(source.path(), "public/index.php", LIMITS)
            .write_to(&mut archive)
            .unwrap();

        Self {
            cache: tempfile::tempdir().unwrap(),
            archive: archive.leak(),
            id: bundle.id().to_string().leak(),
        }
    }

    fn embedded(&self) -> EmbeddedApp {
        EmbeddedApp::new(self.archive, self.id).cache_dir(self.cache.path())
    }

    fn unpacked(&self) -> PathBuf {
        self.cache.path().join(self.id)
    }
}

fn refusal(app: EmbeddedApp) -> EmbeddedAppError {
    match App::embedded(app).unwrap_err() {
        Error::Embedded(error) => error,
        error => panic!("{error:?}"),
    }
}

#[test]
fn an_embedded_app_runs_from_real_files() {
    let fixture = Fixture::new();
    let app = App::embedded(fixture.embedded()).unwrap();
    let root = fixture.unpacked().canonicalize().unwrap();

    assert_eq!(app.root(), root);
    assert_eq!(
        app.get("/?name=Rust").send().unwrap().text(),
        format!("Rust|{0}/public|{0}/public/index.php", root.display())
    );
}

#[test]
fn a_second_start_leaves_the_unpacked_files_alone() {
    let fixture = Fixture::new();
    let index = fixture.unpacked().join("public/index.php");
    let identity = |path: &Path| {
        let file = fs::metadata(path).unwrap();
        (file.ino(), file.ctime(), file.ctime_nsec())
    };

    App::embedded(fixture.embedded()).unwrap();
    let first = identity(&index);
    App::embedded(fixture.embedded()).unwrap();

    assert_eq!(identity(&index), first);
    assert_eq!(fs::read_dir(fixture.cache.path()).unwrap().count(), 1);
}

#[test]
fn a_second_start_needs_no_writable_cache() {
    let fixture = Fixture::new();
    App::embedded(fixture.embedded()).unwrap();
    fs::set_permissions(fixture.cache.path(), fs::Permissions::from_mode(0o555)).unwrap();

    let app = App::embedded(fixture.embedded());

    fs::set_permissions(fixture.cache.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(app.is_ok(), "{app:?}");
}

#[test]
fn unpacked_files_others_can_replace_are_refused() {
    let fixture = Fixture::new();
    App::embedded(fixture.embedded()).unwrap();
    fs::set_permissions(fixture.unpacked(), fs::Permissions::from_mode(0o775)).unwrap();

    let error = refusal(fixture.embedded());

    assert!(
        matches!(
            &error,
            EmbeddedAppError::Unpack(ApplicationBundleError::CacheEntryUntrusted { path, .. })
                if *path == fixture.unpacked()
        ),
        "{error:?}"
    );
}

#[test]
fn a_damaged_copy_is_refused_even_below_another_project() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.cache.path().join("public")).unwrap();
    fs::write(fixture.cache.path().join("composer.json"), "{}").unwrap();
    fs::write(fixture.cache.path().join("public/index.php"), "<?php").unwrap();

    for missing in ["composer.json", "public/index.php"] {
        App::embedded(fixture.embedded()).unwrap();
        fs::remove_file(fixture.unpacked().join(missing)).unwrap();

        assert_damaged(&fixture, fixture.embedded(), missing);
        fs::remove_dir_all(fixture.unpacked()).unwrap();
    }
}

#[test]
fn verifying_on_start_refuses_changed_files() {
    let fixture = Fixture::new();
    App::embedded(fixture.embedded().verify_on_start(true)).unwrap();
    App::embedded(fixture.embedded().verify_on_start(true)).unwrap();
    fs::write(fixture.unpacked().join("public/index.php"), "<?php").unwrap();

    App::embedded(fixture.embedded()).unwrap();
    assert_damaged(&fixture, fixture.embedded().verify_on_start(true), "digest");

    fs::remove_dir_all(fixture.unpacked()).unwrap();
    App::embedded(fixture.embedded().verify_on_start(true)).unwrap();
}

fn assert_damaged(fixture: &Fixture, app: EmbeddedApp, reason: &str) {
    let error = refusal(app);
    let message = error.to_string();

    assert!(
        matches!(&error, EmbeddedAppError::Damaged { path, .. } if *path == fixture.unpacked()),
        "{error:?}"
    );
    for part in [fixture.id, reason, "delete that directory"] {
        assert!(message.contains(part), "{message}");
    }
}
