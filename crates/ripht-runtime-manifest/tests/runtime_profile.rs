use ripht_runtime_manifest::{
    ArtifactReference, ArtifactReferenceError, ExtensionInputs, ExtensionSource,
    RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfileError, RuntimeProfileJsonError,
    RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};

fn minimal_metadata() -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        "4".repeat(64),
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
        RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
        RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
        RuntimeProvenance::new("test")
            .unwrap()
            .with_provider_version("1")
            .unwrap(),
    )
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
    let names: Vec<_> = resolved.iter().map(|extension| extension.name()).collect();

    assert_eq!(names, ["curl", "mbstring", "pdo_mysql", "redis"]);
    assert_eq!(
        resolved.as_slice()[0].sources(),
        &[ExtensionSource::Baseline, ExtensionSource::Explicit]
    );
    assert_eq!(
        resolved.as_slice()[2].sources(),
        &[ExtensionSource::Baseline, ExtensionSource::Composer]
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

    assert!(matches!(
        error,
        ripht_runtime_manifest::ExtensionResolutionError::InvalidName(
            ripht_runtime_manifest::ExtensionNameError::InvalidCharacter {
                source: ExtensionSource::Explicit,
                character: '-'
            }
        )
    ));
}

#[test]
fn explicit_extensions_reject_composer_prefixes() {
    let error = ExtensionInputs {
        explicit_additions: vec!["ext-redis".into()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .expect_err("explicit config uses bare extension names");

    assert!(matches!(
        error,
        ripht_runtime_manifest::ExtensionResolutionError::InvalidName(
            ripht_runtime_manifest::ExtensionNameError::Prefixed {
                source: ExtensionSource::Explicit
            }
        )
    ));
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
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into()],
        composer_required: vec!["ext-mbstring".into()],
        explicit_additions: vec!["redis".into()],
    }
    .resolve()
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
    let metadata = RuntimeProfileMetadata::new(
        "sha256:runtime",
        "4".repeat(64),
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        extensions,
        artifacts,
        RuntimeArtifactDigests::new(
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
        )
        .unwrap(),
        provenance,
    )
    .unwrap();

    let json = metadata.to_json().unwrap();
    let decoded = RuntimeProfileMetadata::from_json(&json).unwrap();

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
  "schema_version": 4,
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
        RuntimeProfileMetadata::from_json(&unknown).unwrap_err(),
        RuntimeProfileJsonError::Json(_)
    ));

    let duplicate = json.replacen(
        "\"runtime_fingerprint\": \"sha256:runtime\",",
        "\"runtime_fingerprint\": \"sha256:runtime\",\n  \"runtime_fingerprint\": \"sha256:runtime\",",
        1,
    );
    assert!(matches!(
        RuntimeProfileMetadata::from_json(&duplicate).unwrap_err(),
        RuntimeProfileJsonError::Json(_)
    ));
}

#[test]
fn profile_schema_and_target_environment_are_explicit() {
    for json in [
        r#"{"schema_version":3}"#,
        r#"{"schema_version":3,"runtime_fingerprint":false}"#,
        r#"{"schema_version":3,"future_field":true}"#,
    ] {
        assert!(matches!(
            RuntimeProfileMetadata::from_json(json).unwrap_err(),
            RuntimeProfileJsonError::Invalid(RuntimeProfileError::UnsupportedSchemaVersion {
                found: 3,
                ..
            })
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
fn profile_requires_a_canonical_build_lock_digest() {
    let uppercase = "A".repeat(64);
    for digest in ["", "4", uppercase.as_str()] {
        assert!(matches!(
            RuntimeProfileMetadata::new(
                "sha256:runtime",
                digest,
                "8.5.0",
                RuntimeSapi::Embed,
                ThreadModel::Nts,
                RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
                ExtensionInputs::new().resolve().unwrap(),
                RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
                RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
                RuntimeProvenance::new("test").unwrap(),
            ),
            Err(RuntimeProfileError::InvalidDigest {
                field: "build_lock_sha256"
            })
        ));
    }
}

#[test]
fn json_rejects_absolute_artifacts() {
    let json = r#"{
        "schema_version": 4,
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
        RuntimeProfileMetadata::from_json(json),
        Err(RuntimeProfileJsonError::Json(_))
    ));
}

#[test]
fn json_rejects_noncanonical_artifact_separators() {
    let json = r#"{
        "schema_version": 4,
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
        RuntimeProfileMetadata::from_json(json),
        Err(RuntimeProfileJsonError::Json(_))
    ));
}

#[test]
fn metadata_rejects_noncanonical_deserialized_extension_order() {
    let json = r#"{
        "schema_version": 4,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [
            {"name": "redis", "sources": ["explicit"]},
            {"name": "curl", "sources": ["baseline"]}
        ],
        "artifacts": {"prefix": "prefix", "worker": "bin/worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    assert!(matches!(
        RuntimeProfileMetadata::from_json(json),
        Err(RuntimeProfileJsonError::Invalid(
            RuntimeProfileError::ExtensionsNotSorted { .. }
        ))
    ));
}

#[test]
fn direct_metadata_deserialization_validates_nested_invariants() {
    let json = r#"{
        "schema_version": 4,
        "runtime_fingerprint": "sha256:runtime",
        "build_lock_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
        "php_version": "8.5.0",
        "sapi": "embed",
        "thread_model": "nts",
        "target": {"triple": "x86_64-unknown-linux-musl"},
        "extensions": [
            {"name": "curl", "sources": ["baseline"]}
        ],
        "artifacts": {"prefix": "C:php", "worker": "bin/worker", "php": "bin/php"},
        "artifact_digests": {"worker": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "php": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb"},
        "provenance": {"provider": "test", "provider_version": null, "source_digest": null, "link_plan_digest": null}
    }"#;

    let result = serde_json::from_str::<RuntimeProfileMetadata>(json);
    assert!(
        result.is_err(),
        "direct deserialization must validate artifacts"
    );
}
