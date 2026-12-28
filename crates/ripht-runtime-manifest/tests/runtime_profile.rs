use ripht_runtime_manifest::{
    ArtifactReference, ArtifactReferenceError, BuiltExtension, BuiltExtensions, ExtensionArtifact,
    ExtensionInputs, ExtensionOrigin, ExtensionSource, PhpExtensionName, PhpExtensionNameError,
    ResolvedExtensions, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfile,
    RuntimeProfileError, RuntimeProfileInput, RuntimeProfileJsonError, RuntimeProvenance,
    RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};

const DIGEST: &str = "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb";

fn name(value: &str) -> PhpExtensionName {
    PhpExtensionName::new(value).unwrap()
}

fn minimal_metadata() -> RuntimeProfile {
    RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: "4".repeat(64),
        php_version: "8.5.0".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        extensions: BuiltExtensions::default(),
        artifacts: RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new("test")
            .unwrap()
            .with_provider_version("1")
            .unwrap(),
    })
    .unwrap()
}

#[test]
fn resolution_is_canonical_and_records_all_sources() {
    let inputs = ExtensionInputs {
        baseline: vec!["PDO_MYSQL".into(), "curl".into()],
        composer_required: vec!["ext-pdo_mysql".into(), "MbString".into()],
        explicit_additions: vec![" curl ".into(), "redis".into()],
    };

    let resolved = inputs.resolve().expect("valid extension inputs");
    let extensions: Vec<_> = resolved
        .iter()
        .map(|extension| (extension.name().as_str(), extension.sources()))
        .collect();

    assert_eq!(
        extensions,
        [
            (
                "curl",
                &[ExtensionSource::Baseline, ExtensionSource::Explicit][..]
            ),
            ("mbstring", &[ExtensionSource::Composer]),
            (
                "pdo_mysql",
                &[ExtensionSource::Baseline, ExtensionSource::Composer]
            ),
            ("redis", &[ExtensionSource::Explicit]),
        ]
    );
}

#[test]
fn resolution_is_independent_of_input_order() {
    let first = ExtensionInputs {
        baseline: vec!["zlib".into(), "curl".into()],
        composer_required: vec!["ext-mbstring".into()],
        explicit_additions: vec!["redis".into()],
    }
    .resolve()
    .unwrap();

    let second = ExtensionInputs {
        baseline: vec!["curl".into(), "ZLIB".into()],
        composer_required: vec!["MBSTRING".into()],
        explicit_additions: vec!["REDIS".into()],
    }
    .resolve()
    .unwrap();

    assert_eq!(first, second);
}

#[test]
fn invalid_extension_names_are_typed() {
    let error = ExtensionInputs {
        explicit_additions: vec!["pdo-mysql".into()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .expect_err("hyphenated names are not canonical");

    assert_eq!(
        error,
        ripht_runtime_manifest::ExtensionResolutionError::InvalidName(
            ripht_runtime_manifest::ExtensionNameError::InvalidCharacter {
                source: ExtensionSource::Explicit,
                name: "pdo-mysql".into(),
                character: '-'
            }
        )
    );
    assert_eq!(
        error.to_string(),
        "explicit extension name 'pdo-mysql' contains invalid character '-'"
    );
}

#[test]
fn the_composer_name_of_opcache_is_the_opcache_extension() {
    let resolved = ExtensionInputs {
        composer_required: vec!["ext-zend-opcache".into()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .unwrap();

    let names: Vec<_> = resolved.iter().map(|extension| extension.name()).collect();
    assert_eq!(names, ["opcache"]);
}

#[test]
fn explicit_extensions_reject_composer_prefixes() {
    let error = ExtensionInputs {
        explicit_additions: vec!["ext-redis".into()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .expect_err("explicit config uses bare extension names");

    assert_eq!(
        error,
        ripht_runtime_manifest::ExtensionResolutionError::InvalidName(
            ripht_runtime_manifest::ExtensionNameError::Prefixed {
                source: ExtensionSource::Explicit,
                name: "ext-redis".into(),
            }
        )
    );
    assert_eq!(
        error.to_string(),
        "explicit extension name 'ext-redis' must omit the 'ext-' prefix"
    );
}

#[test]
fn artifact_references_reject_absolute_and_traversal_paths() {
    for value in [
        "/tmp/runtime",
        "C:\\runtime\\worker",
        "C:runtime\\worker",
        "\\\\server\\share",
        "../worker",
    ] {
        assert!(matches!(
            ArtifactReference::new(value),
            Err(ArtifactReferenceError::Absolute | ArtifactReferenceError::Traversal)
        ));
    }

    assert_eq!(
        ArtifactReference::new("bin\\worker").unwrap().as_str(),
        "bin/worker"
    );
}

#[test]
fn runtime_artifacts_expose_all_bundle_references() {
    let artifacts = RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap();

    assert_eq!(artifacts.prefix().as_str(), "prefix");
    assert_eq!(artifacts.worker().as_str(), "bin/worker");
    assert_eq!(artifacts.php().as_str(), "bin/php");
}

#[test]
fn metadata_json_round_trips_without_absolute_paths() {
    let extensions = BuiltExtensions::new([
        BuiltExtension::builtin(
            name("curl"),
            [ExtensionSource::Baseline],
            Some("8.5.0".to_string()),
        )
        .unwrap(),
        BuiltExtension::builtin(name("mbstring"), [ExtensionSource::Composer], None).unwrap(),
        BuiltExtension::third_party(
            name("redis"),
            [ExtensionSource::Explicit],
            Some("6.2.0".to_string()),
            ExtensionArtifact::new(DIGEST, "https://example.com/redis.tgz").unwrap(),
        )
        .unwrap(),
    ])
    .unwrap();
    let artifacts = RuntimeArtifacts::new("prefix", "bin/ripht-worker", "bin/php").unwrap();
    let provenance = RuntimeProvenance::new("test")
        .unwrap()
        .with_provider_version("1")
        .unwrap()
        .with_source_digest("sha256:source")
        .unwrap()
        .with_link_plan_digest("sha256:link-plan")
        .unwrap();
    let metadata = RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: "4".repeat(64),
        php_version: "8.5.0".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        extensions,
        artifacts,
        artifact_digests: RuntimeArtifactDigests::new(
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
        )
        .unwrap(),
        provenance,
    })
    .unwrap();

    let json = metadata.to_json().unwrap();
    let decoded = RuntimeProfile::from_json(&json).unwrap();

    assert_eq!(decoded, metadata);
    assert_eq!(decoded.artifacts().php().as_str(), "bin/php");
    assert!(!json.contains("/tmp"));
    assert!(!json.contains("C:\\\\"));
}

#[test]
fn metadata_json_has_a_stable_schema_snapshot() {
    let metadata = minimal_metadata();

    assert_eq!(
        metadata.to_json().unwrap(),
        r#"{
  "schema_version": 5,
  "runtime_fingerprint": "sha256:runtime",
  "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
  "php_version": "8.5.0",
  "sapi": "embed",
  "thread_model": "nts",
  "target": {
    "triple": "x86_64-unknown-linux-musl"
  },
  "extensions": [],
  "artifacts": {
    "prefix": "prefix",
    "worker": "bin/worker",
    "php": "bin/php"
  },
  "artifact_digests": {
    "worker": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "php": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  },
  "provenance": {
    "provider": "test",
    "provider_version": "1",
    "source_digest": null,
    "link_plan_digest": null
  }
}"#,
    );
}

#[test]
fn profile_json_rejects_unknown_and_duplicate_top_level_fields() {
    let json = minimal_metadata().to_json().unwrap();
    let unknown = json.replacen(
        "\"php_version\":",
        "\"future_field\": true,\n  \"php_version\":",
        1,
    );
    assert!(matches!(
        RuntimeProfile::from_json(&unknown).unwrap_err(),
        RuntimeProfileJsonError::Json(_)
    ));

    let duplicate = json.replacen(
        "\"runtime_fingerprint\": \"sha256:runtime\",",
        "\"runtime_fingerprint\": \"sha256:runtime\",\n  \"runtime_fingerprint\": \"sha256:runtime\",",
        1,
    );
    assert!(matches!(
        RuntimeProfile::from_json(&duplicate).unwrap_err(),
        RuntimeProfileJsonError::Json(_)
    ));
}

#[test]
fn profile_schema_and_target_environment_are_explicit() {
    for (json, found) in [
        (r#"{"schema_version":3}"#, 3),
        (r#"{"schema_version":4}"#, 4),
        (r#"{"schema_version":4,"runtime_fingerprint":false}"#, 4),
        (r#"{"schema_version":4,"future_field":true}"#, 4),
    ] {
        assert!(matches!(
            RuntimeProfile::from_json(json).unwrap_err(),
            RuntimeProfileJsonError::Invalid(RuntimeProfileError::UnsupportedSchemaVersion {
                found: rejected,
                expected: 5,
            }) if rejected == found
        ));
    }
    assert_ne!(
        RuntimeTargetTriple::new("x86_64-unknown-linux-gnu").unwrap(),
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
    );
    assert_eq!(
        RuntimeTargetTriple::new("x86_64-unknown-linux-gnu")
            .unwrap()
            .environment(),
        Some("gnu"),
    );
    assert_eq!(
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl")
            .unwrap()
            .environment(),
        Some("musl"),
    );
}

#[test]
fn windows_msvc_targets_name_their_os_and_environment() {
    let target = RuntimeTargetTriple::new("x86_64-pc-windows-msvc").unwrap();
    assert_eq!(target.os(), Some("windows"));
    assert_eq!(target.environment(), Some("msvc"));
}

#[test]
fn profile_requires_a_canonical_build_lock_digest() {
    let uppercase = "A".repeat(64);
    for digest in ["", "4", uppercase.as_str()] {
        assert!(matches!(
            RuntimeProfile::new(RuntimeProfileInput {
                runtime_fingerprint: "sha256:runtime".into(),
                build_lock_sha256: digest.into(),
                php_version: "8.5.0".into(),
                sapi: RuntimeSapi::Embed,
                thread_model: ThreadModel::Nts,
                target: RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
                extensions: BuiltExtensions::default(),
                artifacts: RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
                artifact_digests: RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64))
                    .unwrap(),
                provenance: RuntimeProvenance::new("test").unwrap(),
            }),
            Err(RuntimeProfileError::InvalidDigest {
                field: "build_lock_sha256"
            })
        ));
    }
}

#[test]
fn json_rejects_absolute_artifacts() {
    let json = r#"{
        "schema_version": 5,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [],
        "artifacts": {"prefix": "/tmp/php", "worker": "bin/worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    assert!(matches!(
        RuntimeProfile::from_json(json),
        Err(RuntimeProfileJsonError::Json(_))
    ));
}

#[test]
fn json_rejects_noncanonical_artifact_separators() {
    let json = r#"{
        "schema_version": 5,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [],
        "artifacts": {"prefix": "prefix", "worker": "bin\\worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    assert!(matches!(
        RuntimeProfile::from_json(json),
        Err(RuntimeProfileJsonError::Json(_))
    ));
}

#[test]
fn metadata_rejects_noncanonical_deserialized_extension_order() {
    let json = r#"{
        "schema_version": 5,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [
            {"name": "redis", "sources": ["explicit"], "origin": "builtin", "version": null, "artifact": null},
            {"name": "curl", "sources": ["baseline"], "origin": "builtin", "version": null, "artifact": null}
        ],
        "artifacts": {"prefix": "prefix", "worker": "bin/worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    assert!(matches!(
        RuntimeProfile::from_json(json),
        Err(RuntimeProfileJsonError::Invalid(
            RuntimeProfileError::ExtensionsNotSorted { .. }
        ))
    ));
}

#[test]
fn direct_metadata_deserialization_validates_nested_invariants() {
    let json = r#"{
        "schema_version": 5,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [
            {"name": "curl", "sources": ["baseline"], "origin": "builtin", "version": null, "artifact": null}
        ],
        "artifacts": {"prefix": "C:php", "worker": "bin/worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    let error = serde_json::from_str::<RuntimeProfile>(json).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("artifact reference must not be absolute"),
        "{error}"
    );
}

fn built(names: &[&str]) -> BuiltExtensions {
    BuiltExtensions::new(names.iter().map(|value| {
        BuiltExtension::builtin(name(value), [ExtensionSource::Baseline], None).unwrap()
    }))
    .unwrap()
}

#[test]
fn an_ordered_set_of_extension_names_answers_lookups_by_str() {
    use std::collections::{BTreeMap, BTreeSet};

    let names = ["curl", "igbinary", "mbstring"]
        .into_iter()
        .map(name)
        .collect::<BTreeSet<_>>();

    assert!(names.contains("igbinary"));
    assert!(names.contains("curl"));
    assert!(!names.contains("redis"));
    assert!(!names.contains("Igbinary"));
    assert_eq!(
        names.get("mbstring").map(PhpExtensionName::as_str),
        Some("mbstring")
    );

    let versions = names
        .iter()
        .cloned()
        .zip(["8.5.12", "3.2.16", "8.5.12"])
        .collect::<BTreeMap<_, _>>();

    assert_eq!(versions.get("igbinary"), Some(&"3.2.16"));
    assert_eq!(versions.get("redis"), None);
}

#[test]
fn extension_names_accept_only_the_canonical_spelling() {
    for accepted in ["curl", "pdo_mysql", "zlib2", "a_b", "0"] {
        assert_eq!(PhpExtensionName::new(accepted).unwrap().as_str(), accepted);
    }

    assert_eq!(PhpExtensionName::new(""), Err(PhpExtensionNameError::Empty));
    assert_eq!(
        PhpExtensionName::new("ext-curl"),
        Err(PhpExtensionNameError::Prefixed)
    );
    for (rejected, character) in [
        ("Curl", 'C'),
        ("pdo-mysql", '-'),
        ("redis ", ' '),
        ("zlib.x", '.'),
        ("é", 'é'),
    ] {
        assert_eq!(
            PhpExtensionName::new(rejected),
            Err(PhpExtensionNameError::InvalidCharacter { character }),
            "{rejected:?}"
        );
    }
}

#[test]
fn dependency_sorts_after_every_requesting_source() {
    assert!(ExtensionSource::Explicit < ExtensionSource::Dependency);

    let extension = BuiltExtension::builtin(
        name("curl"),
        [
            ExtensionSource::Explicit,
            ExtensionSource::Baseline,
            ExtensionSource::Baseline,
        ],
        None,
    )
    .unwrap();

    assert_eq!(
        extension.sources(),
        [ExtensionSource::Baseline, ExtensionSource::Explicit]
    );
    assert_eq!(ExtensionSource::Dependency.to_string(), "dependency");
}

#[test]
fn built_extensions_serialize_provenance_origin_version_and_artifact() {
    let extensions = BuiltExtensions::new([
        BuiltExtension::builtin(
            name("libxml"),
            [ExtensionSource::Dependency],
            Some("8.5.0".to_string()),
        )
        .unwrap(),
        BuiltExtension::third_party(
            name("igbinary"),
            [ExtensionSource::Explicit],
            Some("3.2.16".to_string()),
            ExtensionArtifact::new(DIGEST, "https://example.com/igbinary-3.2.16.tgz").unwrap(),
        )
        .unwrap(),
    ])
    .unwrap();

    assert_eq!(
        serde_json::to_string(&extensions).unwrap(),
        concat!(
            r#"[{"name":"igbinary","sources":["explicit"],"origin":"third_party","#,
            r#""version":"3.2.16","artifact":{"sha256":"306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb","#,
            r#""location":"https://example.com/igbinary-3.2.16.tgz"}},"#,
            r#"{"name":"libxml","sources":["dependency"],"origin":"builtin","#,
            r#""version":"8.5.0","artifact":null}]"#,
        )
    );
    let origins: Vec<_> = extensions
        .iter()
        .map(|extension| {
            (
                extension.origin(),
                extension.artifact().map(ExtensionArtifact::location),
            )
        })
        .collect();
    assert_eq!(
        origins,
        [
            (
                ExtensionOrigin::ThirdParty,
                Some("https://example.com/igbinary-3.2.16.tgz")
            ),
            (ExtensionOrigin::Builtin, None),
        ]
    );
    assert_eq!(
        serde_json::from_str::<BuiltExtensions>(&serde_json::to_string(&extensions).unwrap())
            .unwrap(),
        extensions
    );
}

#[test]
fn built_extensions_are_sorted_and_reject_duplicates() {
    let sorted = built(&["zlib", "curl", "mbstring"]);
    let names = sorted
        .iter()
        .map(|extension| extension.name().as_str())
        .collect::<Vec<_>>();

    assert_eq!(names, ["curl", "mbstring", "zlib"]);
    let curl = built(&["curl"]).iter().next().unwrap().clone();
    assert!(matches!(
        BuiltExtensions::new([curl.clone(), curl]),
        Err(RuntimeProfileError::DuplicateExtension { name }) if name == "curl"
    ));

    let unsorted = r#"[
        {"name":"zlib","sources":["baseline"],"origin":"builtin","version":null,"artifact":null},
        {"name":"curl","sources":["baseline"],"origin":"builtin","version":null,"artifact":null}
    ]"#;
    let error = serde_json::from_str::<BuiltExtensions>(unsorted).unwrap_err();
    assert!(error.to_string().contains("sorted"), "{error}");
}

#[test]
fn built_extension_invariants_are_refused() {
    assert!(matches!(
        BuiltExtension::builtin(
            name("curl"),
            [ExtensionSource::Dependency, ExtensionSource::Baseline],
            None
        ),
        Err(RuntimeProfileError::DependencyMixedWithRequest { name }) if name == "curl"
    ));
    assert!(matches!(
        BuiltExtension::builtin(name("curl"), [], None),
        Err(RuntimeProfileError::EmptyExtensionSources { .. })
    ));
    for version in ["", " 8.5.0", "8.5.0\n"] {
        assert!(matches!(
            BuiltExtension::builtin(
                name("curl"),
                [ExtensionSource::Baseline],
                Some(version.to_string())
            ),
            Err(RuntimeProfileError::InvalidExtensionVersion { .. })
        ));
    }
    assert!(matches!(
        ExtensionArtifact::new("ABC", "https://example.com/a"),
        Err(RuntimeProfileError::InvalidDigest { .. })
    ));
    for location in ["", " https://example.com/a", "https://example.com/a\n"] {
        assert!(matches!(
            ExtensionArtifact::new(DIGEST, location),
            Err(RuntimeProfileError::InvalidExtensionArtifactLocation)
        ));
    }

    let mismatched = [
        (
            r#"{"name":"curl","sources":["baseline"],"origin":"third_party","version":null,"artifact":null}"#,
            "origin that disagrees with its artifact",
        ),
        (
            concat!(
                r#"{"name":"curl","sources":["baseline"],"origin":"builtin","version":null,"#,
                r#""artifact":{"sha256":"306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb","location":"x"}}"#
            ),
            "origin that disagrees with its artifact",
        ),
        (
            r#"{"name":"curl","sources":["baseline","baseline"],"origin":"builtin","version":null,"artifact":null}"#,
            "unsorted or duplicate sources",
        ),
        (
            r#"{"name":"curl","sources":["explicit","baseline"],"origin":"builtin","version":null,"artifact":null}"#,
            "unsorted or duplicate sources",
        ),
        (
            r#"{"name":"curl","sources":[],"origin":"builtin","version":null,"artifact":null}"#,
            "has no sources",
        ),
        (
            r#"{"name":"curl","sources":["baseline"],"origin":"builtin","version":null,"artifact":null,"extra":1}"#,
            "unknown field",
        ),
    ];
    for (json, refusal) in mismatched {
        let error = serde_json::from_str::<BuiltExtension>(json).unwrap_err();
        assert!(error.to_string().contains(refusal), "{json}: {error}");
    }
}

#[test]
fn requested_extensions_refuse_the_provider_only_dependency_source() {
    let requested = r#"[{"name":"zlib","sources":["dependency"]}]"#;

    let error = serde_json::from_str::<ResolvedExtensions>(requested).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("provider-only dependency source"),
        "{error}"
    );
    assert!(
        serde_json::from_str::<ResolvedExtensions>(r#"[{"name":"zlib","sources":["baseline"]}]"#)
            .is_ok()
    );
}

#[test]
fn profile_json_reports_the_index_of_an_invalid_extension() {
    let metadata = RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: "4".repeat(64),
        php_version: "8.5.0".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        extensions: built(&["curl", "mbstring"]),
        artifacts: RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new("test").unwrap(),
    })
    .unwrap();
    let json = metadata.to_json().unwrap();

    assert!(matches!(
        RuntimeProfile::from_json(&json.replace("\"mbstring\"", "\"MbString\"")),
        Err(RuntimeProfileJsonError::Invalid(
            RuntimeProfileError::InvalidResolvedExtension {
                index: 1,
                error: PhpExtensionNameError::InvalidCharacter { character: 'M' },
                ..
            }
        ))
    ));
    assert_eq!(RuntimeProfile::from_json(&json).unwrap(), metadata);
}
