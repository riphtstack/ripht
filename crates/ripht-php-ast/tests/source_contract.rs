//! Parser, projection, query, and policy contracts of the source engine.

use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;

use ripht_php_ast::{
    CodeNodeKind, DeclarationKind, DeclarationQuery, JsonSourceAdapter, NodeQuery, ReferenceKind,
    ReferenceQuery, SourceEngine, SourceFactKind, SourceFactPolicy, SourceFactQuery, TargetKind,
    TokenQuery, TypeKind, TypeQuery, TypeQueryFilter, VendorScope, Visibility,
    final_expression_range,
};
use serde_json::Value;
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

fn json(engine: &SourceEngine, request: Value) -> Value {
    serde_json::from_str(&JsonSourceAdapter::new(engine).dispatch(&request.to_string()))
        .expect("decode response")
}

#[test]
fn bare_source_is_wrapped_without_changing_offsets() {
    let payload = engine().parse(b"class Demo {}", Some("demo.php"));

    assert!(payload.file.wrapped);
    assert_eq!(payload.tokens[0].text, "class");
    assert_eq!(payload.tokens[0].span.start_offset, 0);
    assert_eq!(payload.declarations[0].name_span.start_offset, 6);
}

#[test]
fn tagged_source_remains_unwrapped() {
    let payload = engine().parse(b"<?php function demo() {}", Some("tagged.php"));

    assert!(!payload.file.wrapped);
    assert!(
        payload
            .declarations
            .iter()
            .any(|record| record.kind == DeclarationKind::Function)
    );
}

#[test]
fn syntax_errors_are_typed_and_source_relative() {
    let payload = engine().parse(b"class {", Some("broken.php"));

    assert!(payload.has_errors);
    assert!(!payload.errors.is_empty());
    assert!(payload.errors.iter().all(|error| error.file.is_none()));
    assert!(
        payload
            .errors
            .iter()
            .all(|error| error.span.start_line >= 1)
    );
}

#[test]
fn declarations_keep_qualified_identity_and_member_context() {
    let payload = engine().parse(
        b"namespace App\\Domain; class Demo { public function run(): void {} }",
        Some("demo.php"),
    );

    assert_eq!(payload.declarations[0].fqn, "App\\Domain\\Demo");
    assert_eq!(
        payload.declarations[0].namespace.as_deref(),
        Some("App\\Domain")
    );
    assert_eq!(payload.declarations[1].fqn, "App\\Domain\\Demo::run");
    assert_eq!(
        payload.declarations[1].declaring_type.as_deref(),
        Some("App\\Domain\\Demo")
    );
}

#[test]
fn class_names_resolve_as_in_php() {
    let payload = engine().parse(
        br#"<?php
        namespace App\Http;
        use App\Foo;
        use App\{Mark, Tag as Label, function Helper, const LIMIT};
        class A extends foo {}
        class B extends namespace\Base {}
        class C extends NAMESPACE\Base {}
        class D extends \App\Base {}
        class F extends Helper {}
        class G extends LIMIT {}
        #[LABEL]
        class E implements mark {}
        "#,
        Some("names.php"),
    );
    let parents = payload
        .types
        .iter()
        .flat_map(|record| &record.extends)
        .collect::<Vec<_>>();
    let last = payload.types.last().expect("class E");

    assert_eq!(
        parents,
        [
            "App\\Foo",
            "App\\Http\\Base",
            "App\\Http\\Base",
            "App\\Base",
            "App\\Http\\Helper",
            "App\\Http\\LIMIT"
        ]
    );
    assert_eq!(last.implements, ["App\\Mark"]);
    assert_eq!(last.attributes, ["App\\Tag"]);
}

fn declared(source: &str) -> Vec<(DeclarationKind, String)> {
    engine()
        .parse(source.as_bytes(), Some("demo.php"))
        .declarations
        .into_iter()
        .map(|record| (record.kind, record.fqn))
        .collect()
}

#[test]
fn declarations_inside_blocks_and_bodies_are_found() {
    use DeclarationKind::{Class, Constant, Function, Interface, Method};

    let found = declared(
        r#"<?php
        namespace App;
        if (!function_exists('App\helper')) {
            function helper(): void {}
            interface InIf {}
        }
        { function in_block(): void {} }
        const LIMIT = 1;
        function outer(): void {
            function inner(): void {}
            class InFunction {}
        }
        class Model {
            public function run(): void { function in_method(): void {} }
        }
        "#,
    );

    assert_eq!(
        found,
        [
            (Function, "App\\helper"),
            (Interface, "App\\InIf"),
            (Function, "App\\in_block"),
            (Constant, "App\\LIMIT"),
            (Function, "App\\outer"),
            (Function, "App\\inner"),
            (Class, "App\\InFunction"),
            (Class, "App\\Model"),
            (Method, "App\\Model::run"),
            (Function, "App\\in_method"),
        ]
        .map(|(kind, fqn)| (kind, fqn.to_string()))
    );
}

#[test]
fn promoted_constructor_parameters_are_properties() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(SourceFactPolicy::default().injection_attribute("Inject"))
        .build();
    let payload = engine.parse(
        br#"<?php
        class Model {
            public function __construct(
                #[Inject] private string $name,
                readonly int $id,
                public private(set) int $count,
                protected(set) int $limit,
                string $hooked { set => $value; },
                string $plain = '',
            ) {}
        }"#,
        Some("model.php"),
    );
    let properties = payload
        .declarations
        .iter()
        .filter(|record| record.kind == DeclarationKind::Property)
        .map(|record| record.fqn.as_str())
        .collect::<Vec<_>>();
    let facts = payload
        .source_facts
        .iter()
        .map(|fact| (fact.kind, fact.target_kind, fact.target_name.as_str()))
        .collect::<Vec<_>>();

    assert_eq!(
        properties,
        [
            "Model::$name",
            "Model::$id",
            "Model::$count",
            "Model::$limit",
            "Model::$hooked",
        ]
    );
    assert_eq!(
        payload.types[0].properties,
        ["$count", "$hooked", "$id", "$limit", "$name"]
    );
    assert_eq!(
        facts,
        [
            (
                SourceFactKind::Attribute,
                TargetKind::Parameter,
                "Model::__construct"
            ),
            (
                SourceFactKind::Attribute,
                TargetKind::Property,
                "Model::$name"
            ),
            (
                SourceFactKind::InjectProperty,
                TargetKind::Property,
                "Model::$name"
            ),
        ]
    );
}

#[test]
fn enum_cases_and_interfaces_are_recorded() {
    let payload = engine().parse(
        b"<?php namespace App; enum Suit: string implements HasLabel { case Hearts = 'h'; const Wild = self::Hearts; }",
        Some("suit.php"),
    );
    let case = payload
        .declarations
        .iter()
        .find(|record| record.fqn == "App\\Suit::Hearts")
        .expect("enum case");

    assert_eq!(case.kind.as_str(), "enum-case");
    assert_eq!(case.declaring_type.as_deref(), Some("App\\Suit"));
    assert_eq!(payload.types[0].implements, ["App\\HasLabel"]);
    assert_eq!(payload.types[0].constants, ["Hearts", "Wild"]);
}

#[test]
fn anonymous_classes_have_the_name_php_gives_them() {
    let payload = engine().parse(
        br#"<?php
        namespace App;
        return [
            new class($outer->value) { public function up(): void { run(); } },
            new class extends Migration implements Reversible {},
            new class implements Reversible, \Countable {},
        ];"#,
        Some("migration.php"),
    );
    let types = payload
        .types
        .iter()
        .map(|record| (record.fqn.as_str(), record.implements.len()))
        .collect::<Vec<_>>();
    let context_of = |name: &str| {
        let reference = payload
            .references
            .iter()
            .find(|reference| reference.name == name)
            .expect(name);
        reference.context.as_deref()
    };
    let up = payload
        .nodes
        .iter()
        .find(|node| node.kind == CodeNodeKind::Method)
        .expect("method node");

    assert_eq!(
        types,
        [
            ("class@anonymous", 0),
            ("App\\Migration@anonymous", 1),
            ("App\\Reversible@anonymous", 2),
        ]
    );
    assert_eq!(payload.types[0].methods, ["up"]);
    assert_eq!(up.context.as_deref(), Some("class@anonymous"));
    assert_eq!(context_of("run"), Some("class@anonymous::up"));
    assert_eq!(context_of("value"), None);
}

#[test]
fn fact_names_match_the_class_an_import_names() {
    let source = br#"<?php
        namespace App\Http;
        use App\Attributes\Inject;
        use App\Attributes as Marks;
        use App\Contracts\Dispatches;
        use App\Dispatch\HandlerMap as Table;
        use Other\Inject as OtherInject;
        class Handler implements Dispatches {
            #[Inject] private object $imported;
            #[Marks\Inject] private object $through_alias;
            #[\App\Attributes\Inject] private object $full;
            #[OtherInject] private object $other;
            public object $table { get => Table::from([$this->show(...)]); }
            public function show(#[Inject] $input): void {}
        }"#;
    let facts = |policy: SourceFactPolicy| {
        let engine = SourceEngine::builder()
            .worker_count(NonZeroUsize::MIN)
            .fact_policy(policy.table_factory("Map", "from"))
            .build();
        engine
            .parse(source, Some("handler.php"))
            .source_facts
            .into_iter()
            .filter(|fact| fact.kind != SourceFactKind::Attribute)
            .map(|fact| {
                let subject = fact.property.or(fact.parameter).unwrap_or_default();
                (fact.kind, fact.name, subject)
            })
            .collect::<Vec<_>>()
    };
    let fact = |kind, name: &str, subject: &str| (kind, name.to_string(), subject.to_string());
    let inject = "App\\Attributes\\Inject";

    assert_eq!(
        facts(
            SourceFactPolicy::default()
                .injection_attribute("\\app\\Attributes\\Inject")
                .validation_attribute(inject)
                .dispatchable_interface("App\\Contracts\\Dispatches", Some("table".into()))
        ),
        [
            fact(SourceFactKind::InjectProperty, inject, "$imported"),
            fact(SourceFactKind::InjectProperty, inject, "$through_alias"),
            fact(SourceFactKind::InjectProperty, inject, "$full"),
            fact(SourceFactKind::DispatchableVerbSignature, "show", ""),
            fact(SourceFactKind::ValidateParameter, inject, "$input"),
        ]
    );
    assert_eq!(
        facts(SourceFactPolicy::default().injection_attribute("Inject")),
        [
            fact(SourceFactKind::InjectProperty, inject, "$imported"),
            fact(SourceFactKind::InjectProperty, inject, "$through_alias"),
            fact(SourceFactKind::InjectProperty, inject, "$full"),
            fact(SourceFactKind::InjectProperty, "Other\\Inject", "$other"),
        ]
    );
    assert_eq!(
        facts(SourceFactPolicy::default().injection_attribute("\\Inject")),
        []
    );
}

#[test]
fn a_property_has_the_visibility_php_gives_it_in_any_modifier_order() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(SourceFactPolicy::default().injection_attribute("Inject"))
        .build();
    let payload = engine.parse(
        br#"<?php class Model {
            #[Inject] private(set) protected object $first;
            #[Inject] protected private(set) object $second;
            #[Inject] private(set) object $third;
        }"#,
        Some("model.php"),
    );
    let visibility = payload
        .source_facts
        .iter()
        .filter(|fact| fact.kind == SourceFactKind::InjectProperty)
        .map(|fact| (fact.visibility, fact.read_visibility))
        .collect::<Vec<_>>();

    assert_eq!(
        visibility,
        [
            (Some(Visibility::Protected), Some(Visibility::Protected)),
            (Some(Visibility::Protected), Some(Visibility::Protected)),
            (None, Some(Visibility::Public)),
        ]
    );
}

#[test]
fn callables_and_static_properties_are_references() {
    let payload = engine().parse(
        br#"<?php
        class Router {
            public static int $count = 3;
            public function all(): array {
                return [strlen(...), $this->show(...), Router::get(...), self::$count, self::$$name];
            }
        }"#,
        Some("router.php"),
    );
    let references = payload
        .references
        .iter()
        .map(|reference| {
            (
                reference.kind,
                reference.name.as_str(),
                reference.receiver.as_deref(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        references,
        [
            (ReferenceKind::Function, "strlen", None),
            (ReferenceKind::Method, "show", Some("$this")),
            (ReferenceKind::Variable, "$this", None),
            (ReferenceKind::StaticMethod, "get", Some("Router")),
            (ReferenceKind::Property, "count", Some("self")),
            (ReferenceKind::Variable, "$name", None),
        ]
    );
}

#[test]
fn json_requests_name_an_unknown_field_and_list_the_known_ones() {
    let engine = engine();
    let refusal = |request: &str| {
        let response = json(&engine, request.parse().expect("json request"));

        assert_eq!(response["ok"], false, "{request}");

        response["message"]
            .as_str()
            .and_then(|message| message.strip_prefix("invalid source query request: "))
            .unwrap_or_else(|| panic!("{response}"))
            .to_string()
    };

    assert_eq!(
        refusal(r#"{"op":"query_types","root":".","query":{"is_final":true}}"#),
        "unknown field `is_final`, expected one of `kind`, `name`, `fqn`, `namespace`, `file`, \
         `abstract`, `final`, `readonly`, `extends`, `implements`, `trait`, `attribute`, \
         `method`, `property`, `constant`"
    );
    assert_eq!(
        refusal(r#"{"op":"query_types","root":".","query":{"kind":"klass"}}"#),
        "unknown variant `klass`, expected one of `class`, `interface`, `trait`, `enum`"
    );
    assert_eq!(
        refusal(r#"{"op":"index_project","root":".","include_vendor":true}"#),
        "unknown field `include_vendor`, expected one of `root`, `vendor_scope`, \
         `descriptor_fingerprint`"
    );
    assert_eq!(
        refusal(r#"{"op":"parse_file","path":"a.php","vendor_scope":"include"}"#),
        "unknown field `vendor_scope`, expected `path`"
    );
    assert_eq!(
        refusal(r#"{"op":"parse_source","sorce":"$x"}"#),
        "unknown field `sorce`, expected one of `source`, `source_hex`, `name`"
    );

    for op in [
        "query_declarations",
        "query_tokens",
        "query_nodes",
        "query_references",
        "query_source_facts",
    ] {
        let message = refusal(&format!(
            r#"{{"op":"{op}","root":".","query":{{"nmae":"x"}}}}"#
        ));

        assert!(
            message.starts_with("unknown field `nmae`, expected one of `kind`"),
            "{op}: {message}"
        );
    }
}

#[test]
fn a_whole_file_parses_the_same_from_memory_and_from_disk() {
    let engine = engine();
    let directory = TempDir::new().expect("directory");
    let file = directory.path().join("page.php");
    let whole_files = [
        "\u{feff}<?php function page() {}",
        "#!/usr/bin/env php\n<?php function page() {}",
        "\u{feff}#!/usr/bin/env php\n<?php function page() {}",
        "<?PHP function page() {}",
        "<?\nfunction page() {}",
        "\n  <?php function page() {}",
        "<!doctype html>\n<p><?php function page() {} ?></p>",
        "<p><?php function page() {} ?></p>",
    ];
    let snippets = [
        "function page() {}",
        "<<<TEXT\nhello\nTEXT; function page() {}",
        "#! a comment\nfunction page() {}",
        "# a comment\nfunction page() {}",
    ];

    for source in whole_files {
        fs::write(&file, source).expect("write source");

        let from_disk = engine.parse_file(&file).expect("parse file");
        let from_memory = engine.parse(source.as_bytes(), None);

        assert!(!from_memory.file.wrapped, "{source:?}");
        assert!(
            !from_memory.has_errors,
            "{source:?}: {:?}",
            from_memory.errors
        );
        assert_eq!(from_memory.declarations.len(), 1, "{source:?}");
        assert_eq!(
            format!("{:?}", from_memory.declarations),
            format!("{:?}", from_disk.declarations)
        );
    }

    for source in snippets {
        let parsed = engine.parse(source.as_bytes(), None);

        assert!(parsed.file.wrapped, "{source:?}");
        assert!(!parsed.has_errors, "{source:?}: {:?}", parsed.errors);
        assert_eq!(parsed.declarations.len(), 1, "{source:?}");
    }
}

#[test]
fn projection_records_calls_accesses_and_receivers() {
    let payload = engine().parse(
        br#"namespace App;
        class Demo {
            public function run(): void {
                $value = helper($this->name());
                $this->prop;
                $this?->maybe();
                self::make();
                self::VALUE;
            }
        }"#,
        Some("demo.php"),
    );

    for (kind, name, receiver) in [
        (ReferenceKind::Function, "helper", None),
        (ReferenceKind::Method, "name", Some("$this")),
        (ReferenceKind::Method, "maybe", Some("$this")),
        (ReferenceKind::StaticMethod, "make", Some("self")),
        (ReferenceKind::Property, "prop", Some("$this")),
        (ReferenceKind::ClassConstant, "VALUE", Some("self")),
    ] {
        assert!(payload.references.iter().any(|reference| {
            reference.kind == kind
                && reference.name == name
                && reference.receiver.as_deref() == receiver
        }));
    }
    assert!(
        payload
            .nodes
            .iter()
            .all(|node| node.kind.as_str() != "variable")
    );
}

#[test]
fn hex_transport_accepts_non_utf8_source_bytes() {
    let payload = json(
        &engine(),
        serde_json::json!({
            "op": "parse_source",
            "source_hex": "636c6173732044656d6f207b7dff",
            "name": "demo.php"
        }),
    );

    assert_eq!(payload["ok"], true);
    assert_eq!(payload["declarations"][0]["name"], "Demo");
}

#[test]
fn hex_transport_rejects_odd_length() {
    let payload = json(
        &engine(),
        serde_json::json!({"op": "parse_source", "source_hex": "f"}),
    );

    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["message"],
        "source_hex must contain an even number of characters"
    );
}

#[test]
fn hex_transport_rejects_non_hex_characters() {
    let payload = json(
        &engine(),
        serde_json::json!({"op": "parse_source", "source_hex": "no"}),
    );

    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["message"],
        "source_hex contains a non-hex character"
    );
}

#[test]
fn source_hex_takes_precedence_when_both_transports_are_present() {
    let payload = json(
        &engine(),
        serde_json::json!({
            "op": "parse_source",
            "source": "class Wrong {}",
            "source_hex": "636c61737320436f7272656374207b7d"
        }),
    );

    assert_eq!(payload["declarations"][0]["name"], "Correct");
}

#[test]
fn parse_source_requires_one_source_transport() {
    let payload = json(
        &engine(),
        serde_json::json!({"op": "parse_source", "name": "empty.php"}),
    );

    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["message"],
        "parse_source queries require source or source_hex"
    );
}

#[test]
fn caller_default_name_applies_only_when_name_is_missing_or_blank() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .default_source_name("consumer://inline.php")
        .build();

    assert_eq!(
        engine.parse(b"class A {}", None).file.name,
        "consumer://inline.php"
    );
    assert_eq!(
        engine.parse(b"class B {}", Some("   ")).file.name,
        "consumer://inline.php"
    );
    assert_eq!(
        engine.parse(b"class C {}", Some("chosen.php")).file.name,
        "chosen.php"
    );
}

#[test]
fn final_expression_range_maps_to_original_source() {
    let source = "$value = 21;\n$value * 2";
    let range = final_expression_range(source).expect("locate final expression");

    assert_eq!(&source[range], "$value * 2");
}

#[test]
fn final_expression_range_rejects_assignments_and_tag_only_input() {
    assert!(final_expression_range("$value = 42").is_none());
    assert!(final_expression_range("<?php").is_none());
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
fn default_fact_policy_does_not_assign_framework_meaning() {
    let payload = engine().parse(
        br#"#[Hydrate] final class Work {
            #[Hydrate] private object $service;
            public function __invoke(#[Check] mixed $input): mixed {}
        }"#,
        Some("work.php"),
    );

    assert!(payload.source_facts.iter().all(|fact| {
        fact.kind != SourceFactKind::InjectProperty
            && fact.kind != SourceFactKind::ValidateParameter
            && fact.kind != SourceFactKind::ExecutableSignature
    }));
}

#[test]
fn bare_function_and_method_parameter_attributes_both_produce_attribute_facts() {
    let payload = engine().parse(
        br#"<?php
        function handle(#[Check] Input $input): void {}
        final class Work {
            public function process(#[Check] Input $input): void {}
        }"#,
        Some("work.php"),
    );

    let parameter_attributes = payload
        .source_facts
        .iter()
        .filter(|fact| {
            fact.kind == SourceFactKind::Attribute && fact.target_kind == TargetKind::Parameter
        })
        .collect::<Vec<_>>();

    assert_eq!(parameter_attributes.len(), 2);

    let function_fact = parameter_attributes
        .iter()
        .find(|fact| fact.target_name == "handle")
        .expect("function parameter attribute fact");
    assert_eq!(function_fact.declaring_type, None);

    let method_fact = parameter_attributes
        .iter()
        .find(|fact| fact.target_name == "Work::process")
        .expect("method parameter attribute fact");
    assert_eq!(method_fact.declaring_type.as_deref(), Some("Work"));
}

#[test]
fn executable_method_classification_is_caller_defined() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(SourceFactPolicy::default().executable_method("execute"))
        .build();
    let payload = engine.parse(
        b"final class Work { public function execute(string $input): int {} public function __invoke(): void {} }",
        Some("work.php"),
    );
    let executable = payload
        .source_facts
        .iter()
        .filter(|fact| fact.kind == SourceFactKind::ExecutableSignature)
        .collect::<Vec<_>>();

    assert_eq!(executable.len(), 1);
    assert_eq!(executable[0].name, "execute");
    assert_eq!(executable[0].parameters[0].name, "$input");
    assert_eq!(executable[0].return_type.as_deref(), Some("int"));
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
fn constructor_style_table_assignment_is_caller_defined() {
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .fact_policy(
            SourceFactPolicy::default()
                .dispatchable_interface("HandlerBoundary", Some("handlers".to_string()))
                .table_factory("Map", "from")
                .table_assignment_method("configure"),
        )
        .build();
    let payload = engine.parse(
        br#"interface HandlerBoundary {}
        final class HandlerMap {}
        final class Work implements HandlerBoundary {
            private HandlerMap $handlers;
            public function configure() {
                $this->handlers = HandlerMap::from(['GET /' => $this->show(...)]);
            }
            public function show(): array {}
        }"#,
        Some("work.php"),
    );

    assert!(payload.source_facts.iter().any(|fact| {
        fact.kind == SourceFactKind::DispatchableVerbSignature && fact.name == "show"
    }));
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
