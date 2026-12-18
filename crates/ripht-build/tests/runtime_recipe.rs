use ripht_build::{
    BuildSapi, PackageSourcePolicy, RuntimeRecipe, RuntimeRecipeError, RuntimeRecipeJsonError,
};
use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};

fn recipe() -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs {
            baseline: vec!["igbinary".to_string(), "pdo_mysql".to_string()],
            composer_required: vec!["ext-curl".to_string()],
            explicit_additions: vec!["redis".to_string()],
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .package("libjpeg")
    .package("freetype")
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .configuration_file_path("/etc/example/php")
    .unwrap()
    .source_override(
        "openssl",
        "https://example.com/openssl.tar.gz",
        "a".repeat(64),
    )
    .unwrap()
    .build()
    .unwrap()
}

#[test]
fn recipe_is_canonical_and_has_a_stable_identity() {
    let first = recipe();
    let second = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        first.extensions().clone(),
    )
    .package("freetype")
    .package("libjpeg")
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .sapi(BuildSapi::Embed)
    .sapi(BuildSapi::Cli)
    .source_override(
        "openssl",
        "https://example.com/openssl.tar.gz",
        "a".repeat(64),
    )
    .unwrap()
    .configuration_file_path("/etc/example/php")
    .unwrap()
    .build()
    .unwrap();

    assert_eq!(first, second);
    assert_eq!(first.sha256().unwrap(), second.sha256().unwrap());
    assert_eq!(first.sapis(), &[BuildSapi::Cli, BuildSapi::Embed]);
    assert_eq!(first.packages(), &["freetype", "libjpeg"]);
    assert_eq!(
        first.package_source_policy(),
        PackageSourcePolicy::PreferBinary
    );
    assert_eq!(
        first.source_overrides()["openssl"].sha256(),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    let expected = r#"{
  "schema_version": 1,
  "php_version": "8.5.14",
  "target": {
    "triple": "aarch64-apple-darwin"
  },
  "thread_model": "nts",
  "sapis": [
    "cli",
    "embed"
  ],
  "extensions": [
    {
      "name": "curl",
      "sources": [
        "composer"
      ]
    },
    {
      "name": "igbinary",
      "sources": [
        "baseline"
      ]
    },
    {
      "name": "pdo_mysql",
      "sources": [
        "baseline"
      ]
    },
    {
      "name": "redis",
      "sources": [
        "explicit"
      ]
    }
  ],
  "packages": [
    "freetype",
    "libjpeg"
  ],
  "package_source_policy": "prefer_binary",
  "php_configuration": {
    "file_path": "/etc/example/php",
    "scan_directory": null
  },
  "source_overrides": {
    "openssl": {
      "location": "https://example.com/openssl.tar.gz",
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    }
  }
}"#;
    assert_eq!(first.to_json().unwrap(), expected);
    assert_eq!(
        first.sha256().unwrap(),
        "25160b294fbc9efe1a03b1648943b70f57e414d17964f8479869f764caac7a24",
    );
}

#[test]
fn recipe_round_trips_without_provider_output() {
    let recipe = recipe();
    let json = recipe.to_json().unwrap();
    let decoded = RuntimeRecipe::from_json(&json).unwrap();

    assert_eq!(decoded, recipe);
    assert!(!json.contains("runtime_fingerprint"));
    assert!(!json.contains("artifact_digests"));
    assert!(!json.contains("provider"));
}

#[test]
fn recipe_rejects_unknown_fields() {
    let mut value = serde_json::to_value(recipe()).unwrap();
    value["unexpected"] = serde_json::json!(true);

    let error = RuntimeRecipe::from_json(&value.to_string()).unwrap_err();

    assert!(matches!(error, RuntimeRecipeJsonError::Json(_)));
}

#[test]
fn malformed_or_noncanonical_recipe_is_refused() {
    let missing_sapi = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .build()
    .unwrap_err();
    assert!(matches!(missing_sapi, RuntimeRecipeError::MissingSapi));

    let mut value = serde_json::to_value(recipe()).unwrap();
    value["sapis"].as_array_mut().unwrap().reverse();
    let error = RuntimeRecipe::from_json(&value.to_string()).unwrap_err();
    assert!(matches!(
        error,
        RuntimeRecipeJsonError::Invalid(RuntimeRecipeError::NotCanonical { .. })
    ));

    for value in [
        "",
        "\n",
        " https://example.com/source",
        "https://example.com/source ",
        "https://example.com/source\nheader",
    ] {
        let error = RuntimeRecipe::builder(
            "8.5.14",
            RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .source_override("openssl", value, "a".repeat(64))
        .unwrap_err();
        assert!(matches!(error, RuntimeRecipeError::InvalidValue { .. }));
    }

    for version in ["8.6.1", "8.6.2", "8.5.14"] {
        assert!(
            RuntimeRecipe::builder(
                version,
                RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
                ExtensionInputs::new().resolve().unwrap(),
            )
            .sapi(BuildSapi::Embed)
            .build()
            .is_ok(),
            "{version} is a version PHP reports"
        );
    }

    for version in [
        "8.6.0beta",
        "8.6.0beta0",
        "8.6.0beta03",
        "8.6.0-beta3",
        "8.6.0rc1",
        "8.6.0dev",
        "8.5",
        "8.5.x",
        "8.5.14-rc1",
        "08.5.13",
        "8.05.10",
        "8.5.010",
    ] {
        let error = RuntimeRecipe::builder(
            version,
            RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .build()
        .unwrap_err();
        assert!(matches!(
            error,
            RuntimeRecipeError::InvalidPhpVersion { .. }
        ));
    }

    let error = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override("openssl", "https://example.com/source", "A".repeat(64))
    .unwrap_err();
    assert!(matches!(error, RuntimeRecipeError::InvalidSha256 { .. }));
}

#[test]
fn unpatched_or_unsupported_php_releases_are_refused() {
    for version in [
        "8.5.10",
        "8.5.11",
        "8.4.28",
        "8.5.13",
        "8.6.0",
        "8.6.0beta3",
        "8.6.0RC5",
        "8.3.36",
        "8.7.0alpha1",
    ] {
        let error = RuntimeRecipe::builder(
            version,
            RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .build()
        .unwrap_err();
        assert!(
            matches!(error, RuntimeRecipeError::UnpatchedPhp(_)),
            "{version}: {error}"
        );
    }
    for version in ["8.4.29", "8.5.14", "8.6.1"] {
        RuntimeRecipe::builder(
            version,
            RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .build()
        .unwrap_or_else(|error| panic!("{version}: {error}"));
    }
}

#[test]
fn nested_source_overrides_reject_unknown_fields() {
    let mut value = serde_json::to_value(recipe()).unwrap();
    value["source_overrides"]["openssl"]["unexpected"] = serde_json::json!(true);

    let error = RuntimeRecipe::from_json(&value.to_string()).unwrap_err();

    assert!(matches!(error, RuntimeRecipeJsonError::Json(_)));
}

#[test]
fn recipe_json_rejects_prior_schema_and_duplicate_keys() {
    for json in [
        r#"{"schema_version":0}"#,
        r#"{"schema_version":0,"php_version":false}"#,
        r#"{"schema_version":0,"future_field":true}"#,
    ] {
        assert!(matches!(
            RuntimeRecipe::from_json(json).unwrap_err(),
            RuntimeRecipeJsonError::Invalid(RuntimeRecipeError::UnsupportedSchemaVersion {
                found: 0,
                ..
            })
        ));
    }

    let duplicate_top_level = recipe().to_json().unwrap().replacen(
        "\"php_version\": \"8.5.14\",",
        "\"php_version\": \"8.5.14\",\n  \"php_version\": \"8.5.14\",",
        1,
    );
    assert!(matches!(
        RuntimeRecipe::from_json(&duplicate_top_level).unwrap_err(),
        RuntimeRecipeJsonError::Json(_)
    ));

    let duplicate_override = recipe().to_json().unwrap().replacen(
        "\"openssl\": {",
        "\"openssl\": {\"location\": \"https://example.com/openssl.tar.gz\", \"sha256\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"},\n    \"openssl\": {",
        1,
    );
    assert!(matches!(
        RuntimeRecipe::from_json(&duplicate_override).unwrap_err(),
        RuntimeRecipeJsonError::Json(_)
    ));
}

#[test]
fn builder_rejects_duplicate_single_value_settings() {
    let builder = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .configuration_file_path("/etc/php")
    .unwrap();
    assert!(matches!(
        builder.configuration_file_path("/opt/php").unwrap_err(),
        RuntimeRecipeError::DuplicateSetting {
            field: "php_configuration.file_path"
        }
    ));

    let builder = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override("php", "https://example.com/php.tar.gz", "a".repeat(64))
    .unwrap();
    assert!(matches!(
        builder
            .source_override("php", "https://example.com/php-2.tar.gz", "b".repeat(64))
            .unwrap_err(),
        RuntimeRecipeError::DuplicateSetting {
            field: "source_overrides"
        }
    ));
}

#[test]
fn target_environment_is_part_of_recipe_identity() {
    let extensions = ExtensionInputs::new().resolve().unwrap();
    let gnu = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-gnu").unwrap(),
        extensions.clone(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    let musl = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        extensions,
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();

    assert_ne!(gnu, musl);
    assert_ne!(gnu.sha256().unwrap(), musl.sha256().unwrap());
}
