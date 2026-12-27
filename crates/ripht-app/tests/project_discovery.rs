use std::fs;
use std::path::{Path, PathBuf};

use ripht_app::{
    App, ComposerManifestMatch, DiscoveryError, EntrypointPolicy, ProjectSelection,
    RequirementScope, discover_entrypoints, discover_from, locate_composer_from, parse_composer,
};
use tempfile::TempDir;

fn directory(path: &Path) {
    fs::create_dir_all(path).expect("fixture directory");
}

fn file(root: &Path, relative: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        directory(parent);
    }

    fs::write(path, contents).expect("fixture file");
}

fn project(composer: &str) -> TempDir {
    let project = tempfile::tempdir().expect("project");
    file(project.path(), "composer.json", composer);

    project
}

#[test]
fn discovers_current_ancestor_and_explicit_project_paths() {
    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    let nested = root.join("src/Feature");
    directory(&nested);
    file(&root, "composer.json", r#"{"name":"acme/app"}"#);

    let ancestor = discover_from(&nested, None).expect("ancestor discovery");
    assert_eq!(ancestor.selection(), ProjectSelection::Ancestor);
    assert_eq!(
        ancestor.project().expect("project").root().path(),
        root.canonicalize().expect("canonical root")
    );

    let relative =
        discover_from(parent.path(), Some(Path::new("project/src"))).expect("relative discovery");
    assert_eq!(relative.selection(), ProjectSelection::Explicit);
    assert_eq!(
        relative.project().expect("project").composer().package(),
        Some("acme/app")
    );

    let absolute = discover_from(parent.path(), Some(&nested)).expect("absolute discovery");
    assert_eq!(absolute.selection(), ProjectSelection::Explicit);
    assert!(absolute.candidates().is_empty());
}

#[test]
fn a_project_read_at_its_root_is_never_the_one_above() {
    let outer = project(r#"{"name":"acme/outer"}"#);
    let inner = outer.path().join("inner");
    directory(&inner);

    assert!(matches!(
        App::at(&inner),
        Err(DiscoveryError::ReadComposer { path, .. })
            if path == inner.canonicalize().expect("canonical root").join("composer.json")
    ));

    file(&inner, "composer.json", r#"{"name":"acme/inner"}"#);
    let app = App::at(&inner).expect("project at its root");
    assert_eq!(app.descriptor().composer().package(), Some("acme/inner"));
}

#[test]
fn empty_input_uses_the_current_directory_search() {
    let root = project("{}");

    for input in [Path::new(""), Path::new("  \t")] {
        let discovery = discover_from(root.path(), Some(input)).expect("discovery");
        assert_eq!(discovery.selection(), ProjectSelection::Ancestor);
        assert!(discovery.project().is_some());
    }
}

#[test]
fn high_level_discovery_requires_a_project() {
    let root = project("{}");
    let app = App::discover(root.path()).expect("app");

    assert_eq!(
        app.descriptor().root().path(),
        root.path().canonicalize().expect("canonical root")
    );

    let missing = tempfile::tempdir().expect("missing project");
    assert!(matches!(
        App::discover(missing.path()),
        Err(DiscoveryError::ProjectNotFound { .. })
    ));
}

#[test]
fn invalid_project_paths_return_typed_failures() {
    let root = tempfile::tempdir().expect("root");
    let absent = root.path().join("absent");

    assert!(matches!(
        discover_from(root.path(), Some(&absent)),
        Err(DiscoveryError::ResolveProjectPath { path, .. }) if path == absent
    ));

    let ordinary_file = root.path().join("ordinary-file");
    fs::write(&ordinary_file, "contents").expect("ordinary file");
    assert!(matches!(
        discover_from(root.path(), Some(&ordinary_file)),
        Err(DiscoveryError::ProjectPathNotDirectory { path }) if path == ordinary_file.canonicalize().expect("canonical file")
    ));

    let error = discover_from(&ordinary_file, None).expect_err("current directory file");
    assert!(matches!(
        &error,
        DiscoveryError::CurrentDirectoryNotDirectory { path }
            if path == &ordinary_file.canonicalize().expect("canonical file")
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "current directory is not a directory: {}",
            ordinary_file
                .canonicalize()
                .expect("canonical file")
                .display()
        )
    );

    let error = discover_from(root.path(), Some(&ordinary_file)).expect_err("project path file");
    assert_eq!(
        error.to_string(),
        format!(
            "project path is not a directory: {}",
            ordinary_file
                .canonicalize()
                .expect("canonical file")
                .display()
        )
    );
}

#[cfg(unix)]
#[test]
fn nul_project_path_returns_a_typed_failure() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let root = tempfile::tempdir().expect("root");
    let invalid = PathBuf::from(OsString::from_vec(b"bad\0path".to_vec()));

    assert!(matches!(
        discover_from(root.path(), Some(&invalid)),
        Err(DiscoveryError::PathContainsNul { path }) if path == invalid
    ));
}

#[test]
fn invalid_composer_json_preserves_the_parse_source() {
    let root = project("{");
    let error = discover_from(root.path(), None).expect_err("invalid manifest");

    assert!(matches!(error, DiscoveryError::InvalidComposer { .. }));
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn invalid_utf8_composer_json_is_a_read_failure() {
    let root = project("{}");
    file(root.path(), "composer.json", b"{\"name\":\"\xff\"}");
    let error = discover_from(root.path(), None).expect_err("invalid UTF-8 manifest");

    assert!(matches!(error, DiscoveryError::ReadComposer { .. }));
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn removed_composer_json_preserves_the_read_source() {
    let root = project("{}");
    let location = locate_composer_from(root.path(), ComposerManifestMatch::File)
        .expect("lookup")
        .expect("location");
    fs::remove_file(location.path()).expect("remove manifest");

    let error = parse_composer(&location).expect_err("removed manifest");

    assert!(matches!(error, DiscoveryError::ReadComposer { .. }));
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn no_project_reports_only_sorted_immediate_candidates() {
    let root = tempfile::tempdir().expect("root");
    file(root.path(), "zeta/composer.json", "{}");
    file(root.path(), "alpha/composer.json", "{}");
    file(root.path(), "ordinary/child/composer.json", "{}");

    let discovery = discover_from(root.path(), None).expect("no-project discovery");
    let names = discovery
        .candidates()
        .iter()
        .map(|candidate| {
            candidate
                .root()
                .path()
                .file_name()
                .expect("candidate name")
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();

    assert_eq!(discovery.selection(), ProjectSelection::None);
    assert!(discovery.project().is_none());
    assert_eq!(names, ["alpha", "zeta"]);
    assert!(
        discovery
            .candidates()
            .iter()
            .all(|candidate| candidate.composer_path().is_absolute())
    );
}

#[test]
fn package_and_vendor_metadata_preserve_composer_path_semantics() {
    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    directory(&root);
    let canonical_root = root.canonicalize().expect("canonical project");
    let canonical_parent = canonical_root.parent().expect("canonical parent");

    for (manifest, expected_package, expected_vendor) in [
        ("{}", None, canonical_root.join("vendor")),
        (
            r#"{"name":7,"config":{"vendor-dir":".build/vendor"}}"#,
            None,
            canonical_root.join(".build/vendor"),
        ),
        (
            r#"{"name":"acme/app","config":{"vendor-dir":"../shared"}}"#,
            Some("acme/app"),
            canonical_parent.join("shared"),
        ),
    ] {
        file(&root, "composer.json", manifest);
        let discovery = discover_from(&root, None).expect("metadata discovery");
        let composer = discovery.project().expect("project").composer();

        assert_eq!(composer.package(), expected_package);
        assert_eq!(composer.vendor_directory(), expected_vendor);
    }

    let absolute_vendor = parent.path().join("absolute-vendor");
    file(
        &root,
        "composer.json",
        format!(
            r#"{{"config":{{"vendor-dir":{}}}}}"#,
            serde_json::to_string(&absolute_vendor).expect("path json")
        ),
    );
    let discovery = discover_from(&root, None).expect("absolute vendor discovery");
    assert_eq!(
        discovery
            .project()
            .expect("project")
            .composer()
            .vendor_directory(),
        absolute_vendor
    );
}

#[test]
fn composer_source_maps_and_requirements_are_typed() {
    let root = project(
        r#"{
            "autoload": {
                "psr-0": {"Legacy_": "legacy-src", "Shared_": ["shared", "generated-legacy"]},
                "psr-4": {"Acme\\": "src", "Shared\\": ["lib", "generated"]},
                "classmap": ["legacy", 17],
                "files": "bootstrap.php"
            },
            "autoload-dev": {
                "psr-0": {"Legacy_Test_": ["legacy-tests"]},
                "psr-4": {"Acme\\Tests\\": "tests"},
                "files": ["tests/helpers.php"]
            },
            "require": {"php": ">=8.4", "ext-json": true},
            "require-dev": {"phpunit/phpunit": "^12"}
        }"#,
    );

    let discovery = discover_from(root.path(), None).expect("discovery");
    let composer = discovery.project().expect("project").composer();
    let psr0 = composer.autoload().psr0();
    let psr4 = composer.autoload().psr4();

    assert_eq!(psr0.len(), 3);
    assert_eq!(psr0[0].namespace(), "Legacy_");
    assert_eq!(psr0[0].path().declared(), Path::new("legacy-src"));
    assert_eq!(psr4.len(), 3);
    assert_eq!(psr4[0].namespace(), "Acme\\");
    assert_eq!(psr4[0].path().declared(), Path::new("src"));
    assert_eq!(
        psr4[0].path().as_ref(),
        root.path()
            .canonicalize()
            .expect("application root")
            .join("src")
    );
    assert_eq!(composer.autoload().classmap().len(), 1);
    assert_eq!(composer.autoload().files().len(), 1);
    assert_eq!(composer.development_autoload().psr4().len(), 1);
    assert_eq!(composer.development_autoload().psr0().len(), 1);
    assert_eq!(composer.development_autoload().files().len(), 1);
    assert_eq!(composer.requirements().len(), 2);
    assert!(composer.declares_requirement("ext-json", RequirementScope::Production));
    assert!(composer.requirements().iter().any(|requirement| {
        requirement.package() == "php"
            && requirement.constraint() == ">=8.4"
            && requirement.scope() == RequirementScope::Production
    }));
    assert!(composer.requirements().iter().any(|requirement| {
        requirement.package() == "phpunit/phpunit"
            && requirement.scope() == RequirementScope::Development
    }));
}

#[test]
fn composer_preserves_absolute_psr4_declarations() {
    let outside = tempfile::tempdir().expect("source directory");
    let absolute = outside
        .path()
        .canonicalize()
        .expect("absolute source directory");
    let manifest = serde_json::json!({
        "autoload": { "psr-4": { "Greeter\\": &absolute } }
    });
    let app = project(&manifest.to_string());
    let app = App::discover(app.path()).expect("app");
    let path = app.descriptor().composer().autoload().psr4()[0].path();

    assert_eq!(path.declared(), absolute);
    assert_eq!(path.absolute(), absolute);
}

#[test]
fn malformed_optional_composer_shapes_are_ignored() {
    let root = project(
        r#"{
            "name": [],
            "config": {"vendor-dir": false},
            "autoload": {"psr-0": false, "psr-4": [], "classmap": {}, "files": 7},
            "autoload-dev": "invalid",
            "require": [],
            "require-dev": false
        }"#,
    );

    let discovery = discover_from(root.path(), None).expect("discovery");
    let composer = discovery.project().expect("project").composer();

    assert_eq!(composer.package(), None);
    assert_eq!(
        composer.vendor_directory(),
        root.path()
            .canonicalize()
            .expect("canonical root")
            .join("vendor")
    );
    assert_eq!(composer.autoload().psr4(), []);
    assert_eq!(composer.autoload().psr0(), []);
    assert_eq!(composer.autoload().classmap(), []);
    assert_eq!(composer.autoload().files(), []);
    assert_eq!(composer.development_autoload().psr4(), []);
    assert_eq!(composer.requirements(), []);
}

#[test]
fn console_detection_uses_order_and_bounded_php_evidence() {
    let root = project("{}");
    file(root.path(), "artisan", b"\x7fELF compiled binary");
    file(root.path(), "bin/console", "  \n<?php echo 1;");
    file(root.path(), "console", "#!/usr/bin/env php\n");
    file(
        root.path(),
        "bin/app.php",
        b"unreadable contents are irrelevant",
    );

    let entrypoints =
        discover_entrypoints(root.path(), &EntrypointPolicy::default()).expect("entrypoints");

    assert_eq!(
        entrypoints.console().expect("console").script().declared(),
        Path::new("bin/console")
    );

    fs::remove_file(root.path().join("bin/console")).expect("remove opening-tag candidate");
    let entrypoints =
        discover_entrypoints(root.path(), &EntrypointPolicy::default()).expect("entrypoints");
    assert_eq!(
        entrypoints.console().expect("console").script().declared(),
        Path::new("console")
    );
}

#[test]
fn php_extension_is_sufficient_and_directories_are_not_scripts() {
    let root = project("{");
    directory(&root.path().join("artisan"));
    file(root.path(), "bin/console.php", b"\x7fELF");
    let policy = EntrypointPolicy::try_new(
        vec![PathBuf::from("artisan"), PathBuf::from("bin/console.php")],
        Vec::new(),
    )
    .expect("policy");

    let entrypoints = discover_entrypoints(root.path(), &policy).expect("entrypoints");

    assert_eq!(
        entrypoints.console().expect("console").script().declared(),
        Path::new("bin/console.php")
    );
}

#[test]
fn public_root_detection_uses_order_and_requires_a_front_controller() {
    let root = project("{}");
    file(root.path(), "public/robots.txt", "");
    file(root.path(), "web/index.php", "<?php");
    file(root.path(), "htdocs/index.php", "<?php");

    let entrypoints =
        discover_entrypoints(root.path(), &EntrypointPolicy::default()).expect("entrypoints");
    let web = entrypoints.web().expect("web entrypoint");

    assert_eq!(web.public_root().declared(), Path::new("web"));
    assert_eq!(
        web.front_controller().declared(),
        Path::new("web/index.php")
    );
    assert!(web.front_controller().absolute().is_absolute());
}

#[test]
fn custom_entrypoint_policy_rejects_paths_outside_the_project() {
    for invalid in ["", ".", "../console"] {
        assert!(matches!(
            EntrypointPolicy::try_new(vec![PathBuf::from(invalid)], Vec::new()),
            Err(DiscoveryError::InvalidProjectRelativePath { .. })
        ));
    }
}

#[cfg(unix)]
#[test]
fn custom_entrypoint_policy_rejects_non_utf8_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let path = PathBuf::from(OsString::from_vec(b"bin/\xffconsole".to_vec()));

    assert!(matches!(
        EntrypointPolicy::try_new(vec![path.clone()], Vec::new()),
        Err(DiscoveryError::InvalidEntrypointPathEncoding { path: invalid }) if invalid == path
    ));
}

#[cfg(unix)]
#[test]
fn custom_entrypoint_policy_rejects_nul_paths_separately() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let path = PathBuf::from(OsString::from_vec(b"bin/console\0php".to_vec()));

    assert!(matches!(
        EntrypointPolicy::try_new(vec![path.clone()], Vec::new()),
        Err(DiscoveryError::EntrypointPathContainsNul { path: invalid }) if invalid == path
    ));
}

#[cfg(unix)]
#[test]
fn entrypoint_discovery_accepts_inside_links_and_rejects_outside_links() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    let outside = parent.path().join("outside");
    directory(&root);
    directory(&outside);
    file(&root, "composer.json", "{}");
    file(&root, "actual-console", "<?php");
    file(&outside, "console", "<?php");
    file(&outside, "index.php", "<?php");

    directory(&root.join("bin"));
    symlink(root.join("actual-console"), root.join("bin/console")).expect("inside console link");
    symlink(outside.join("console"), root.join("artisan")).expect("outside console link");
    symlink(&outside, root.join("public")).expect("outside public link");

    let entrypoints =
        discover_entrypoints(&root, &EntrypointPolicy::default()).expect("entrypoints");

    assert_eq!(
        entrypoints.console().expect("console").script().declared(),
        Path::new("bin/console")
    );
    assert!(entrypoints.web().is_none());
}

#[cfg(unix)]
#[test]
fn extensionless_console_links_require_php_content_from_the_resolved_target() {
    use std::os::unix::fs::symlink;

    let root = project("{}");
    file(root.path(), "inside/garbage.php", "not a PHP script");
    symlink(
        root.path().join("inside/garbage.php"),
        root.path().join("artisan"),
    )
    .expect("console link");

    let entrypoints =
        discover_entrypoints(root.path(), &EntrypointPolicy::default()).expect("entrypoints");

    assert!(entrypoints.console().is_none());
}

#[cfg(unix)]
#[test]
fn descriptors_retain_resolved_entrypoint_targets_after_link_changes() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    let inside = root.join("inside-console");
    let outside = parent.path().join("outside-console");
    directory(&root.join("bin"));
    file(&root, "composer.json", "{}");
    file(&root, "inside-console", "<?php echo 'inside';");
    file(parent.path(), "outside-console", "<?php echo 'outside';");
    let declared = root.join("bin/console");
    symlink(&inside, &declared).expect("inside link");

    let app = App::discover(&root).expect("app");
    let descriptor = app.descriptor();
    let entrypoint = descriptor.entrypoints().console().expect("console");
    let fingerprint = descriptor.fingerprint().clone();

    fs::remove_file(&declared).expect("remove inside link");
    symlink(&outside, &declared).expect("outside link");

    assert_eq!(entrypoint.script().declared(), Path::new("bin/console"));
    assert_eq!(
        entrypoint.script().absolute(),
        inside.canonicalize().expect("inside")
    );
    assert_eq!(descriptor.fingerprint(), &fingerprint);
    assert_ne!(
        entrypoint.script().absolute(),
        declared.canonicalize().expect("outside")
    );
}

#[test]
fn discovery_fingerprint_tracks_only_discovery_inputs() {
    let root = project(r#"{"name":"acme/app"}"#);
    file(root.path(), "bin/console", "<?php echo 1;");
    file(root.path(), "src/Unrelated.php", "<?php class Unrelated {}");

    let first = discover_from(root.path(), None)
        .expect("first discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();
    file(root.path(), "src/Unrelated.php", "<?php class Changed {}");
    let unrelated = discover_from(root.path(), None)
        .expect("unrelated discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();
    file(root.path(), "bin/console", "<?php echo 2;");
    let entrypoint = discover_from(root.path(), None)
        .expect("entrypoint discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();
    file(root.path(), "composer.json", r#"{"name":"acme/changed"}"#);
    let composer = discover_from(root.path(), None)
        .expect("composer discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();

    assert_eq!(first, unrelated);
    assert_ne!(unrelated, entrypoint);
    assert_ne!(entrypoint, composer);
    assert_eq!(composer.as_str().len(), 64);
}

#[test]
fn discovery_fingerprint_has_a_platform_independent_fixed_vector() {
    let root = project("{}");
    file(root.path(), "bin/console", "<?php echo 1;");
    file(root.path(), "public/index.php", "<?php echo 2;");
    let fingerprint = discover_from(root.path(), None)
        .expect("discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();

    assert_eq!(
        fingerprint.as_str(),
        "315f44db489a3dd7927dc9d666edc59db1443bbdd99c393347382e897a143967"
    );
}

#[test]
fn discovery_fingerprint_is_independent_of_the_project_location() {
    let first = project(r#"{"name":"acme/app"}"#);
    let second = project(r#"{"name":"acme/app"}"#);
    for root in [first.path(), second.path()] {
        file(root, "bin/console", "<?php echo 1;");
        file(root, "public/index.php", "<?php echo 2;");
    }

    let first = App::discover(first.path())
        .expect("first app")
        .descriptor()
        .fingerprint()
        .clone();
    let second = App::discover(second.path())
        .expect("second app")
        .descriptor()
        .fingerprint()
        .clone();

    assert_eq!(first, second);
}

#[cfg(unix)]
#[test]
fn console_target_reselection_changes_the_discovery_fingerprint() {
    use std::os::unix::fs::symlink;

    let root = project("{}");
    file(root.path(), "inside/first", "<?php echo 'same';");
    file(root.path(), "inside/second", "<?php echo 'same';");
    directory(&root.path().join("bin"));
    let declared = root.path().join("bin/console");
    symlink(root.path().join("inside/first"), &declared).expect("first link");
    let first = App::discover(root.path())
        .expect("first app")
        .descriptor()
        .fingerprint()
        .clone();

    fs::remove_file(&declared).expect("remove first link");
    symlink(root.path().join("inside/second"), &declared).expect("second link");
    let second = App::discover(root.path())
        .expect("second app")
        .descriptor()
        .fingerprint()
        .clone();

    assert_ne!(first, second);
}

#[cfg(unix)]
#[test]
fn web_target_reselection_changes_the_discovery_fingerprint() {
    use std::os::unix::fs::symlink;

    let root = project("{}");
    file(root.path(), "sites/first/index.php", "<?php echo 'same';");
    file(root.path(), "sites/second/index.php", "<?php echo 'same';");
    let declared = root.path().join("public");
    symlink(root.path().join("sites/first"), &declared).expect("first link");
    let first = App::discover(root.path())
        .expect("first app")
        .descriptor()
        .fingerprint()
        .clone();

    fs::remove_file(&declared).expect("remove first link");
    symlink(root.path().join("sites/second"), &declared).expect("second link");
    let second = App::discover(root.path())
        .expect("second app")
        .descriptor()
        .fingerprint()
        .clone();

    assert_ne!(first, second);
}

#[test]
fn discovery_fingerprint_streams_complete_large_entrypoints() {
    let root = project("{}");
    let mut console = vec![b'x'; 4 * 1024 * 1024];
    console[..5].copy_from_slice(b"<?php");
    file(root.path(), "bin/console", &console);

    let first = discover_from(root.path(), None)
        .expect("first discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();
    let second = discover_from(root.path(), None)
        .expect("second discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();

    console[4 * 1024 * 1024 - 1] = b'y';
    file(root.path(), "bin/console", &console);
    let changed = discover_from(root.path(), None)
        .expect("changed discovery")
        .project()
        .expect("project")
        .fingerprint()
        .clone();

    assert_eq!(first, second);
    assert_ne!(second, changed);
}

#[test]
fn lower_level_location_can_select_the_first_existing_manifest_path() {
    let root = tempfile::tempdir().expect("root");
    let nested = root.path().join("nested");
    directory(&nested);
    directory(&root.path().join("composer.json"));

    assert!(
        locate_composer_from(&nested, ComposerManifestMatch::File)
            .expect("file lookup")
            .is_none()
    );

    let location = locate_composer_from(&nested, ComposerManifestMatch::ExistingPath)
        .expect("existing lookup")
        .expect("location");
    assert_eq!(
        location.root().path(),
        root.path().canonicalize().expect("root")
    );
    assert!(matches!(
        parse_composer(&location),
        Err(DiscoveryError::ReadComposer { .. })
    ));
}

#[test]
fn composer_locations_make_relative_lookup_results_absolute() {
    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    let nested = root.join("nested");
    directory(&nested);
    file(&root, "composer.json", r#"{"name":"acme/app"}"#);

    let relative = root
        .strip_prefix(parent.path())
        .expect("relative root")
        .join("nested");
    let location = locate_composer_from(&parent.path().join(relative), ComposerManifestMatch::File)
        .expect("lookup")
        .expect("location");
    let composer = parse_composer(&location).expect("composer");

    assert!(location.path().is_absolute());
    assert_eq!(composer.package(), Some("acme/app"));
    assert_eq!(composer.path(), location.path());
}

#[cfg(unix)]
#[test]
fn located_composer_symlinks_remain_metadata_inputs() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("parent");
    let root = parent.path().join("project");
    directory(&root);
    file(parent.path(), "shared.json", r#"{"name":"acme/shared"}"#);
    symlink(
        parent.path().join("shared.json"),
        root.join("composer.json"),
    )
    .expect("composer symlink");

    let location = locate_composer_from(&root, ComposerManifestMatch::File)
        .expect("lookup")
        .expect("location");
    let composer = parse_composer(&location).expect("composer");

    assert_eq!(location.root().path(), root.canonicalize().expect("root"));
    assert_eq!(composer.package(), Some("acme/shared"));
    assert_eq!(
        composer.path(),
        location.root().path().join("composer.json")
    );
}

#[test]
fn structural_entrypoint_discovery_does_not_parse_composer() {
    let root = project("{");
    file(root.path(), "artisan", "#!/usr/bin/env php\n");

    let entrypoints =
        discover_entrypoints(root.path(), &EntrypointPolicy::default()).expect("entrypoints");

    assert_eq!(
        entrypoints.console().expect("console").script().declared(),
        Path::new("artisan")
    );
}
