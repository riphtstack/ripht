//! Focused facade, ownership, and cache identity contracts.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeSet;
use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use ripht_php_ast::{
    DeclarationKind, DeclarationQuery, JsonSourceAdapter, ProjectSourcePolicy, SourceEngine,
    SourceError, SourceFactKind, SourceFactPolicy, VendorScope, final_expression_range,
    project_php_files, project_watch_directories,
};
use serde_json::Value;
use tempfile::TempDir;

fn engine() -> SourceEngine {
    SourceEngine::builder()
        .worker_count(NonZeroUsize::new(2).expect("nonzero worker count"))
        .build()
}

#[test]
fn parses_php_without_starting_php() {
    let payload = engine().parse(
        b"namespace App; final class Example { public function run(): void {} }",
        Some("Example.php"),
    );

    assert!(!payload.has_errors);
    assert_eq!(payload.declarations[0].fqn, "App\\Example");
    assert_eq!(payload.declarations[1].fqn, "App\\Example::run");
    assert_eq!(payload.file.name, "Example.php");
}

#[test]
fn indexes_queries_and_invalidates_immutable_snapshots() {
    let project = TempDir::new().expect("create project");
    fs::create_dir_all(project.path().join("src")).expect("create source directory");
    fs::write(
        project.path().join("src/Example.php"),
        "<?php namespace App; final class Example {}",
    )
    .expect("write source");

    let engine = engine();
    let first = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");
    let cached = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("reuse project index");

    assert_eq!(first.revision(), 1);
    assert_eq!(cached.revision(), 1);
    assert_eq!(first.fingerprint(), cached.fingerprint());

    let found = engine
        .query_declarations(
            project.path(),
            VendorScope::Exclude,
            None,
            &DeclarationQuery {
                kind: Some(DeclarationKind::Class),
                name: Some("Example".to_string()),
                ..DeclarationQuery::default()
            },
        )
        .expect("query declarations");
    assert_eq!(found.declarations.len(), 1);
    assert_eq!(
        found.declarations[0].file.as_deref(),
        Some("src/Example.php")
    );

    fs::write(
        project.path().join("src/Example.php"),
        "<?php namespace App; final class Example { public function run(): void {} }",
    )
    .expect("change source");

    let changed = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("refresh project index");
    assert_eq!(changed.revision(), 2);
    assert_ne!(first.fingerprint(), changed.fingerprint());
    assert_eq!(first.declarations().len(), 1);
    assert_eq!(changed.declarations().len(), 2);
}

#[test]
fn applies_caller_owned_path_and_framework_policy() {
    let project = TempDir::new().expect("create project");
    fs::create_dir_all(project.path().join("src")).expect("create source directory");
    fs::create_dir_all(project.path().join("vendor/package")).expect("create vendor directory");
    fs::create_dir_all(project.path().join("generated")).expect("create generated directory");
    fs::write(
        project.path().join("src/Work.php"),
        r#"<?php
        namespace Example;

        interface HandlerBoundary {}
        final class HandlerMap {}

        final class Work implements HandlerBoundary {
            public HandlerMap $handlers {
                get => HandlerMap::from(['GET /' => $this->show(...)]);
            }

            #[Hydrate]
            private Logger $logger;

            public function show(#[Check] Input $input): array {}
        }"#,
    )
    .expect("write source");
    fs::write(
        project.path().join("vendor/package/Vendor.php"),
        "<?php final class VendorType {}",
    )
    .expect("write vendor source");
    fs::write(
        project.path().join("generated/Generated.php"),
        "<?php final class GeneratedType {}",
    )
    .expect("write generated source");

    let facts = SourceFactPolicy::default()
        .injection_attribute("Hydrate")
        .validation_attribute("Check")
        .dispatchable_interface("HandlerBoundary", Some("handlers".to_string()))
        .table_factory("Map", "from");
    let paths = ProjectSourcePolicy::common().ignoring("generated");
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(facts)
        .project_policy(paths)
        .build();
    let index = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index configured project");

    assert!(
        index
            .types()
            .iter()
            .all(|record| record.name != "VendorType")
    );
    assert!(
        index
            .types()
            .iter()
            .all(|record| record.name != "GeneratedType")
    );
    assert!(index.source_facts().iter().any(|fact| {
        fact.kind == SourceFactKind::InjectProperty && fact.target_name == "Example\\Work::$logger"
    }));
    assert!(index.source_facts().iter().any(|fact| {
        fact.kind == SourceFactKind::ValidateParameter && fact.target_name == "Example\\Work::show"
    }));
    assert!(index.source_facts().iter().any(|fact| {
        fact.kind == SourceFactKind::DispatchableVerbSignature
            && fact.target_name == "Example\\Work::show"
    }));
}

#[test]
fn explicit_vendor_policy_overrides_query_selection() {
    let project = TempDir::new().expect("create project");
    fs::create_dir_all(project.path().join("vendor/package")).expect("create vendor directory");
    fs::write(
        project.path().join("vendor/package/Vendor.php"),
        "<?php final class VendorType {}",
    )
    .expect("write vendor source");

    let cases = [
        (ProjectSourcePolicy::common(), VendorScope::Exclude, false),
        (ProjectSourcePolicy::common(), VendorScope::Include, true),
        (
            ProjectSourcePolicy::common().ignoring("vendor"),
            VendorScope::Include,
            false,
        ),
        (
            ProjectSourcePolicy::common().including("vendor"),
            VendorScope::Exclude,
            true,
        ),
        (
            ProjectSourcePolicy::common()
                .ignoring("vendor")
                .including("vendor"),
            VendorScope::Exclude,
            true,
        ),
        (
            ProjectSourcePolicy::common()
                .including("vendor")
                .ignoring("vendor"),
            VendorScope::Include,
            false,
        ),
    ];

    for (policy, vendor_scope, expected) in cases {
        let engine = SourceEngine::builder()
            .worker_count(NonZeroUsize::MIN)
            .project_policy(policy)
            .build();
        let index = engine
            .index(project.path(), vendor_scope, None)
            .expect("index project");

        assert_eq!(
            index
                .types()
                .iter()
                .any(|record| record.name == "VendorType"),
            expected,
            "{vendor_scope:?}",
        );
    }
}

#[test]
fn build_and_cache_directories_are_skipped_only_directly_below_the_root() {
    let included = |policy: &ProjectSourcePolicy, path: &str| {
        policy.includes_source_file(Path::new(path), VendorScope::Exclude)
    };
    let common = ProjectSourcePolicy::common();

    for directory in [
        "build", "cache", "coverage", "dist", "storage", "target", "tmp", "var",
    ] {
        let below_root = format!("{directory}/Store.php");
        let deeper = format!("src/{directory}/Store.php");

        assert!(!included(&common, &below_root), "{below_root}");
        assert!(included(&common, &deeper), "{deeper}");
        assert!(
            included(&common.clone().including(directory), &below_root),
            "{below_root}"
        );
        assert!(
            !included(&common.clone().ignoring(directory), &deeper),
            "{deeper}"
        );
    }

    for path in [
        "packages/a/vendor/B.php",
        "packages/a/node_modules/B.php",
        "src/.cache/B.php",
    ] {
        assert!(!included(&common, path), "{path}");
    }
}

#[test]
fn whatever_cant_be_read_is_an_error_beside_the_rest_of_the_index() {
    let project = TempDir::new().expect("create project");
    let locked = project.path().join("data");
    let locked_file = project.path().join("Locked.php");
    fs::write(project.path().join("App.php"), "<?php final class App {}").expect("write source");
    fs::write(&locked_file, "<?php final class Locked {}").expect("write source");
    fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o000)).expect("lock file");
    fs::create_dir(&locked).expect("create directory");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock directory");

    let index = engine().index(project.path(), VendorScope::Exclude, None);
    let files = project_php_files(
        project.path(),
        VendorScope::Exclude,
        &ProjectSourcePolicy::common(),
    );
    let directories = project_watch_directories(
        project.path(),
        VendorScope::Exclude,
        &ProjectSourcePolicy::common(),
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock directory");

    let index = index.expect("index the readable files");
    let errors = index
        .errors()
        .iter()
        .map(|error| (error.file.as_deref(), error.message.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(index.types().len(), 1);
    assert_eq!(
        errors,
        [
            (
                Some("Locked.php"),
                "cannot read file: Permission denied (os error 13)"
            ),
            (
                Some("data"),
                "cannot read directory: Permission denied (os error 13)"
            ),
        ]
    );
    assert_eq!(
        files.expect("list files"),
        [project.path().join("App.php"), locked_file]
    );
    assert_eq!(
        directories.expect("list directories"),
        BTreeSet::from([project.path().to_path_buf()])
    );
}

#[test]
fn a_project_below_a_directory_that_cant_be_listed_is_indexed() {
    let home = TempDir::new().expect("create home");
    let project = home.path().join("app");
    fs::create_dir(&project).expect("create project");
    fs::write(project.join("App.php"), "<?php final class App {}").expect("write source");
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o111)).expect("lock home");

    let index = engine().index(&project, VendorScope::Exclude, None);
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).expect("unlock home");

    assert_eq!(index.expect("index the project").types().len(), 1);
}

#[test]
fn a_long_expression_is_indexed_when_the_caller_has_a_small_stack() {
    let project = TempDir::new().expect("create project");
    let long = format!("<?php $text = 'a'{};", " . 'a'".repeat(20_000));

    for name in ["one.php", "two.php"] {
        fs::write(project.path().join(name), &long).expect("write source");

        let root = project.path().to_path_buf();
        let index = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || engine().index(&root, VendorScope::Exclude, None))
            .expect("start thread")
            .join()
            .expect("join thread")
            .expect("index project");

        assert!(index.errors().is_empty(), "{:?}", index.errors());
        assert!(index.files().iter().any(|file| file.name == name));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_whose_name_isnt_utf_8_is_an_error_beside_the_rest_of_the_index() {
    use std::os::unix::ffi::OsStrExt;

    let project = TempDir::new().expect("create project");
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.php");
    fs::write(project.path().join("App.php"), "<?php final class App {}").expect("write source");
    fs::write(project.path().join(name), "<?php final class Cafe {}").expect("write source");

    let index = engine()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index the other files");

    assert_eq!(index.types().len(), 1);
    assert_eq!(index.errors().len(), 1);
    assert_eq!(index.errors()[0].file.as_deref(), Some("caf\u{fffd}.php"));
    assert_eq!(index.errors()[0].message, "the file name isn't UTF-8");
}

#[test]
fn policy_and_descriptor_fingerprints_partition_project_identity() {
    let project = TempDir::new().expect("create project");
    fs::write(
        project.path().join("Example.php"),
        "<?php final class Example {}",
    )
    .expect("write source");

    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .build();
    let first = engine
        .index(project.path(), VendorScope::Exclude, Some("composer-a"))
        .expect("index first project");
    let cached = engine
        .index(project.path(), VendorScope::Exclude, Some("composer-a"))
        .expect("reuse first project");
    let second = engine
        .index(project.path(), VendorScope::Exclude, Some("composer-b"))
        .expect("index second project");

    assert_eq!(first.revision(), 1);
    assert_eq!(cached.revision(), 1);
    assert_eq!(second.revision(), 2);
    assert_ne!(first.fingerprint(), second.fingerprint());
}

#[test]
fn project_and_fact_policies_each_partition_project_identity() {
    let project = TempDir::new().expect("create project");
    fs::write(
        project.path().join("Example.php"),
        "<?php final class Example {}",
    )
    .expect("write source");
    let baseline = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index baseline");
    let project_policy = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(ProjectSourcePolicy::common().ignoring("generated"))
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project policy");
    let fact_policy = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(SourceFactPolicy::default().executable_method("execute"))
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index fact policy");

    assert_ne!(baseline.fingerprint(), project_policy.fingerprint());
    assert_ne!(baseline.fingerprint(), fact_policy.fingerprint());
}

#[test]
fn policy_fingerprints_are_independent_of_builder_insertion_order() {
    let project = TempDir::new().expect("create project");
    fs::write(
        project.path().join("Example.php"),
        "<?php final class Example {}",
    )
    .expect("write source");
    let first_policy = SourceFactPolicy::default()
        .injection_attribute("Hydrate")
        .validation_attribute("Check")
        .executable_method("execute");
    let second_policy = SourceFactPolicy::default()
        .executable_method("execute")
        .validation_attribute("Check")
        .injection_attribute("Hydrate");
    let first = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(first_policy)
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index first policy");
    let second = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(second_policy)
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index second policy");

    assert_eq!(first.fingerprint(), second.fingerprint());
}

#[test]
fn reports_json_errors_and_uses_the_default_source_name() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .default_source_name("consumer://inline.php")
        .build();
    let malformed: Value = serde_json::from_str(&JsonSourceAdapter::new(&engine).dispatch("{"))
        .expect("decode error envelope");
    let parsed: Value = serde_json::from_str(
        &JsonSourceAdapter::new(&engine)
            .dispatch(r#"{"op":"parse_source","source":"class Example {}"}"#),
    )
    .expect("decode parse envelope");

    assert!(
        malformed["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("invalid source query request:"))
    );
    assert_eq!(parsed["file"]["name"], "consumer://inline.php");
}

#[test]
fn reports_typed_root_errors_and_final_expression_ranges() {
    let engine = engine();
    let error = engine
        .index(std::path::Path::new(""), VendorScope::Exclude, None)
        .expect_err("empty root must fail");
    assert!(matches!(error, SourceError::InvalidRoot { .. }));

    let source = "$value = 21; $value * 2";
    let range = final_expression_range(source).expect("find final expression");
    assert_eq!(&source[range], "$value * 2");
    assert!(final_expression_range("$value = 42").is_none());

    for comment in ["// twice", "# twice", "/* twice */"] {
        let source = format!("$value * 2 {comment}");
        let range = final_expression_range(&source).expect("find final expression");

        assert_eq!(&source[range], "$value * 2", "{comment}");
    }
}

#[test]
fn records_of_a_single_source_leave_the_file_out() {
    let engine = engine();
    let request = serde_json::json!({
        "op": "parse_source",
        "source": "<?php #[Route] final class Page { public function show(): int { return $this->id; } } }",
    });
    let response = JsonSourceAdapter::new(&engine).dispatch(&request.to_string());
    let response = serde_json::from_str::<Value>(&response).expect("json response");

    for records in [
        "errors",
        "tokens",
        "declarations",
        "types",
        "nodes",
        "references",
        "source_facts",
    ] {
        let record = &response[records][0];

        assert!(record.is_object(), "{records}");
        assert!(record.get("file").is_none(), "{records}: {record}");
    }
}

#[test]
fn one_snapshot_serves_multiple_queries_from_one_revision() {
    let project = TempDir::new().expect("create project");
    fs::write(
        project.path().join("App.php"),
        "<?php final class App { public function run(): void {} }",
    )
    .expect("write source");
    let engine = engine();
    let index = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");
    let revision = index.revision();
    let classes = index.query_declarations(&DeclarationQuery {
        kind: Some(DeclarationKind::Class),
        ..DeclarationQuery::default()
    });
    let methods = index.query_declarations(&DeclarationQuery {
        kind: Some(DeclarationKind::Method),
        ..DeclarationQuery::default()
    });

    fs::write(
        project.path().join("App.php"),
        "<?php final class Changed {}",
    )
    .expect("change source");

    assert_eq!(classes.meta.revision, Some(revision));
    assert_eq!(methods.meta.revision, Some(revision));
    assert_eq!(classes.declarations[0].name, "App");
    assert_eq!(methods.declarations[0].name, "run");
    assert_eq!(
        index
            .query_declarations(&DeclarationQuery::default())
            .declarations
            .len(),
        2
    );
    assert!(
        engine
            .index(project.path(), VendorScope::Exclude, None)
            .expect("reindex")
            .revision()
            > revision
    );
}

#[test]
fn project_policy_controls_extensions_and_hidden_entries() {
    let project = TempDir::new().expect("create project");
    fs::create_dir(project.path().join(".hidden")).expect("create hidden directory");
    fs::write(project.path().join("App.php"), "<?php final class App {}")
        .expect("write PHP source");
    fs::write(
        project.path().join("Template.phtml"),
        "<?php final class Template {}",
    )
    .expect("write template source");
    fs::write(
        project.path().join(".hidden/Hidden.phtml"),
        "<?php final class Hidden {}",
    )
    .expect("write hidden source");

    let empty = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(ProjectSourcePolicy::empty())
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index with empty policy");
    let templates = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(ProjectSourcePolicy::empty().including_extension("phtml"))
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index templates");
    let hidden = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(
            ProjectSourcePolicy::empty()
                .including_extension("phtml")
                .including_hidden_entries(),
        )
        .build()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index hidden templates");

    assert!(empty.files().is_empty());
    assert_eq!(templates.files().len(), 1);
    assert_eq!(hidden.files().len(), 2);
}

#[test]
fn file_read_errors_preserve_the_path_and_operating_system_source() {
    let project = TempDir::new().expect("create project");
    let missing = project.path().join("Missing.php");
    let error = engine()
        .parse_file(&missing)
        .expect_err("missing source must fail");

    match &error {
        SourceError::SourceRead { path, source } => {
            assert_eq!(path, &missing);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected source error: {other}"),
    }
    assert!(std::error::Error::source(&error).is_some());
}
