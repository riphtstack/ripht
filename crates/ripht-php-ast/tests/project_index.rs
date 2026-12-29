//! What a project index holds, and what queries over one find.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;

use ripht_php_ast::{
    CodeNodeKind, DeclarationKind, DeclarationQuery, NodeQuery, ReferenceKind, ReferenceQuery,
    SourceEngine, SourceFactKind, SourceFactPolicy, SourceFactQuery, TokenQuery, TypeKind,
    TypeQuery, TypeQueryFilter, VendorScope,
};
use tempfile::TempDir;

fn engine() -> SourceEngine {
    SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .build()
}

fn write_source(root: &Path, relative: &str, source: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create source directory");
    }
    fs::write(path, source).expect("write source fixture");
}

#[test]
fn declaration_query_filters_kind_name_fqn_and_file() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Demo.php",
        "<?php namespace App; class Demo { public function run(): void {} }",
    );
    let query = DeclarationQuery {
        kind: Some(DeclarationKind::Method),
        name: Some("run".to_string()),
        fqn: Some("App\\Demo::run".to_string()),
        file: Some("src/Demo.php".to_string()),
    };

    let payload = engine()
        .query_declarations(project.path(), VendorScope::Exclude, None, &query)
        .expect("query declarations");

    assert_eq!(payload.declarations.len(), 1);
}

#[test]
fn token_query_filters_kind_text_and_file() {
    let project = TempDir::new().expect("create project");
    write_source(project.path(), "src/Demo.php", "<?php final class Demo {}");
    write_source(
        project.path(),
        "src/Other.php",
        "<?php final class Other {}",
    );
    let query = TokenQuery {
        kind: Some("Class".to_string()),
        text: Some("class".to_string()),
        file: Some("src/Demo.php".to_string()),
    };

    let payload = engine()
        .query_tokens(project.path(), VendorScope::Exclude, None, &query)
        .expect("query tokens");

    assert_eq!(payload.tokens.len(), 1);
    assert_eq!(payload.tokens[0].file.as_deref(), Some("src/Demo.php"));
}

#[test]
fn a_token_query_names_the_files_that_no_longer_match_the_index() {
    let project = TempDir::new().expect("create project");
    for name in ["Changed", "Deleted", "Same"] {
        write_source(
            project.path(),
            &format!("{name}.php"),
            &format!("<?php final class {name} {{}}"),
        );
    }
    let index = engine()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");
    write_source(project.path(), "Changed.php", "<?php final class Other {}");
    fs::remove_file(project.path().join("Deleted.php")).expect("delete source");

    let payload = index
        .query_tokens(&TokenQuery {
            kind: Some("Class".to_string()),
            ..TokenQuery::default()
        })
        .expect("query tokens");

    let files = payload
        .tokens
        .iter()
        .map(|token| token.file.as_deref())
        .collect::<Vec<_>>();
    let errors = payload
        .errors
        .iter()
        .map(|error| (error.file.as_deref(), error.message.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(files, [Some("Same.php")]);
    assert_eq!(
        errors,
        [
            (
                Some("Changed.php"),
                "the file changed after the project was indexed"
            ),
            (
                Some("Deleted.php"),
                "cannot read file: No such file or directory (os error 2)"
            ),
        ]
    );
}

#[test]
fn node_query_filters_kind_name_context_and_file() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Demo.php",
        "<?php namespace App; class Demo { public function run(): void {} }",
    );
    let query = NodeQuery {
        kind: Some(CodeNodeKind::Method),
        name: Some("run".to_string()),
        file: Some("src/Demo.php".to_string()),
        context: Some("App\\Demo".to_string()),
    };

    let payload = engine()
        .query_nodes(project.path(), VendorScope::Exclude, None, &query)
        .expect("query nodes");

    assert_eq!(payload.nodes.len(), 1);
}

#[test]
fn reference_query_distinguishes_receivers() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Demo.php",
        "<?php class Demo { function run($other) { $this->name(); $other->name(); } }",
    );
    let query = ReferenceQuery {
        kind: Some(ReferenceKind::Method),
        name: Some("name".to_string()),
        receiver: Some("$other".to_string()),
        file: Some("src/Demo.php".to_string()),
        context: Some("Demo::run".to_string()),
    };

    let payload = engine()
        .query_references(project.path(), VendorScope::Exclude, None, &query)
        .expect("query references");

    assert_eq!(payload.references.len(), 1);
    assert_eq!(payload.references[0].receiver.as_deref(), Some("$other"));
}

#[test]
fn type_query_follows_imported_and_transitive_interfaces() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Contracts.php",
        r#"<?php
        namespace Library;
        interface Boundary {}
        interface LocalBoundary extends Boundary {}
        "#,
    );
    write_source(
        project.path(),
        "src/Types.php",
        r#"<?php
        namespace App;
        use Library\Boundary;
        use Library\LocalBoundary as ImportedBoundary;
        class Direct implements Boundary {}
        class Transitive implements ImportedBoundary {}
        class ParentType implements Boundary {}
        class ChildType extends ParentType {}
        class Plain {}
        "#,
    );

    let payload = engine()
        .query_types(
            project.path(),
            VendorScope::Exclude,
            None,
            &TypeQuery {
                kind: Some(TypeKind::Class),
                implements: Some("Library\\Boundary".to_string()),
                ..TypeQuery::default()
            },
        )
        .expect("query types");
    let names = payload
        .types
        .iter()
        .map(|record| record.name.as_str())
        .collect::<Vec<_>>();

    assert_eq!(names, ["Direct", "Transitive", "ParentType", "ChildType"]);
}

#[test]
fn type_queries_compare_class_names_without_letter_case() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Types.php",
        r#"<?php
        namespace App;
        interface Boundary {}
        interface LocalBoundary extends boundary {}
        trait Shared {}
        class Base implements LOCALBOUNDARY {}
        #[\Marker] class Page extends base { use shared; }
        "#,
    );
    let index = engine()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");
    let page = |query: TypeQuery| {
        index
            .query_types(&TypeQuery {
                name: Some("Page".to_string()),
                ..query
            })
            .types
            .len()
    };

    assert_eq!(
        page(TypeQuery {
            implements: Some("App\\Boundary".to_string()),
            ..TypeQuery::default()
        }),
        1
    );
    assert_eq!(
        page(TypeQuery {
            extends: Some("App\\Base".to_string()),
            ..TypeQuery::default()
        }),
        1
    );
    assert_eq!(
        page(TypeQuery {
            trait_name: Some("App\\Shared".to_string()),
            ..TypeQuery::default()
        }),
        1
    );
    assert_eq!(
        page(TypeQuery {
            attribute: Some("marker".to_string()),
            ..TypeQuery::default()
        }),
        1
    );

    let known = index.query_types(&TypeQuery {
        extends: Some("app\\page".to_string()),
        ..TypeQuery::default()
    });
    assert!(known.types.is_empty());
    assert!(known.warnings.is_empty());
}

#[test]
fn type_query_filters_qualities_members_and_file() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Types.php",
        r#"<?php
        #[Marker]
        final class Selected {
            use SharedBehavior;
            public const VALUE = 1;
            public string $name;
            public function run(): void {}
        }
        trait SharedBehavior {}
        class Other {}
        "#,
    );
    let query = TypeQuery {
        kind: Some(TypeKind::Class),
        file: Some("src/Types.php".to_string()),
        is_abstract: Some(false),
        is_final: Some(true),
        is_readonly: Some(false),
        trait_name: Some("SharedBehavior".to_string()),
        attribute: Some("Marker".to_string()),
        method: Some("run".to_string()),
        property: Some("$name".to_string()),
        constant: Some("VALUE".to_string()),
        ..TypeQuery::default()
    };

    let engine = engine();
    let payload = engine
        .query_types(project.path(), VendorScope::Exclude, None, &query)
        .expect("query types");

    assert_eq!(payload.types.len(), 1, "types: {:#?}", payload.types);
    assert_eq!(payload.types[0].name, "Selected");
}

#[test]
fn missing_type_filter_target_emits_a_machine_readable_warning() {
    let project = TempDir::new().expect("create project");
    write_source(project.path(), "src/Type.php", "<?php class Plain {}");

    let payload = engine()
        .query_types(
            project.path(),
            VendorScope::Exclude,
            None,
            &TypeQuery {
                implements: Some("Missing\\Boundary".to_string()),
                ..TypeQuery::default()
            },
        )
        .expect("query types");

    assert!(payload.types.is_empty());
    assert_eq!(payload.warnings[0].code, "type_target_not_indexed");
    assert_eq!(payload.warnings[0].filter, TypeQueryFilter::Implements);
    assert_eq!(payload.warnings[0].target, "Missing\\Boundary");
}

#[test]
fn configured_attribute_and_dispatch_facts_are_queryable() {
    let project = TempDir::new().expect("create project");
    write_source(
        project.path(),
        "src/Work.php",
        r#"<?php
        interface HandlerBoundary {}
        final class HandlerMap {}
        final class Work implements HandlerBoundary {
            public HandlerMap $handlers {
                get => HandlerMap::from(['GET /' => $this->show(...)]);
            }
            #[Hydrate]
            private Logger $logger;
            public function show(#[Check] Input $input): array {}
        }
        "#,
    );
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(
            SourceFactPolicy::default()
                .injection_attribute("Hydrate")
                .validation_attribute("Check")
                .dispatchable_interface("HandlerBoundary", Some("handlers".to_string()))
                .table_factory("Map", "from"),
        )
        .build();

    for kind in [
        SourceFactKind::InjectProperty,
        SourceFactKind::ValidateParameter,
        SourceFactKind::DispatchableVerbSignature,
    ] {
        let payload = engine
            .query_source_facts(
                project.path(),
                VendorScope::Exclude,
                None,
                &SourceFactQuery {
                    kind: Some(kind),
                    ..SourceFactQuery::default()
                },
            )
            .expect("query source facts");
        assert_eq!(payload.source_facts.len(), 1, "missing {kind:?}");
    }
}

#[test]
fn vendor_sources_require_explicit_opt_in() {
    let project = TempDir::new().expect("create project");
    write_source(project.path(), "src/App.php", "<?php final class App {}");
    write_source(
        project.path(),
        "vendor/package/Dependency.php",
        "<?php final class Dependency {}",
    );
    let engine = engine();
    let without = engine
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index application");
    let with = engine
        .index(project.path(), VendorScope::Include, None)
        .expect("index dependencies");

    assert_eq!(without.files().len(), 1);
    assert_eq!(with.files().len(), 2);
    assert_ne!(without.fingerprint(), with.fingerprint());
}

#[test]
fn project_records_are_sorted_by_relative_path() {
    let project = TempDir::new().expect("create project");
    write_source(project.path(), "src/Zulu.php", "<?php class Zulu {}");
    write_source(project.path(), "src/Alpha.php", "<?php class Alpha {}");
    write_source(
        project.path(),
        "src/Nested/Middle.php",
        "<?php class Middle {}",
    );

    let index = engine()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");
    let paths = index
        .file_identities()
        .iter()
        .map(|identity| identity.path.as_str())
        .collect::<Vec<_>>();

    assert_eq!(
        paths,
        ["src/Alpha.php", "src/Nested/Middle.php", "src/Zulu.php"]
    );
}

#[test]
fn indexed_parse_errors_are_attributed_to_files() {
    let project = TempDir::new().expect("create project");
    write_source(project.path(), "src/Broken.php", "<?php class {");

    let index = engine()
        .index(project.path(), VendorScope::Exclude, None)
        .expect("index project");

    assert!(
        index
            .errors()
            .iter()
            .any(|error| error.file.as_deref() == Some("src/Broken.php"))
    );
}
