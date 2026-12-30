use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeBuildLockCreateError, RuntimeBuildLockError, RuntimeBuildLockJsonError,
    RuntimeBuildLockProfileError, RuntimeBuildLockRecipeError, RuntimeRecipe,
};
use ripht_runtime_manifest::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, ExtensionSource, PhpExtensionName,
    ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfile, RuntimeProfileInput,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use sha2::{Digest, Sha256};

mod support;

use support::with_source;

fn extension_name(name: &str) -> PhpExtensionName {
    PhpExtensionName::new(name).unwrap()
}

/// Records each requested extension as bundled with PHP, keeping its request sources.
fn closure(recipe: &RuntimeRecipe) -> BuiltExtensions {
    BuiltExtensions::new(recipe.extensions().iter().map(|extension| {
        BuiltExtension::builtin(
            extension.name().clone(),
            extension.sources().iter().copied(),
            Some(recipe.php_version().to_string()),
        )
        .unwrap()
    }))
    .unwrap()
}

fn lock(
    recipe: &RuntimeRecipe,
    provider: ProviderPin,
    artifacts: Vec<ResolvedArtifact>,
) -> Result<RuntimeBuildLock, RuntimeBuildLockCreateError> {
    RuntimeBuildLock::new(recipe, provider, closure(recipe), artifacts)
}

fn recipe(php_version: &str) -> RuntimeRecipe {
    RuntimeRecipe::builder(
        php_version,
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs {
            baseline: vec!["igbinary".into()],
            composer_required: vec!["ext-curl".into()],
            explicit_additions: vec![],
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap()
}

fn provider() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        "f".repeat(64),
    )
    .unwrap()
}

fn artifact(name: &str, kind: ResolvedArtifactKind, byte: char) -> ResolvedArtifact {
    ResolvedArtifact::new(
        name,
        kind,
        format!("https://example.com/{name}.tar.gz"),
        byte.to_string().repeat(64),
    )
    .unwrap()
}

fn recipe_with_override(policy: PackageSourcePolicy) -> RuntimeRecipe {
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(policy)
    .build()
    .unwrap();

    with_source(
        &recipe,
        "php",
        "https://example.com/php.tar.gz",
        &"1".repeat(64),
    )
}

fn profile(
    recipe: &RuntimeRecipe,
    build_lock_sha256: String,
    target: RuntimeTargetTriple,
    provider_name: &str,
) -> RuntimeProfile {
    profile_with_extensions(
        recipe,
        build_lock_sha256,
        target,
        provider_name,
        closure(recipe),
    )
}

fn profile_with_extensions(
    recipe: &RuntimeRecipe,
    build_lock_sha256: String,
    target: RuntimeTargetTriple,
    provider_name: &str,
    extensions: BuiltExtensions,
) -> RuntimeProfile {
    RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256,
        php_version: recipe.php_version().into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target,
        extensions,
        artifacts: RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new(provider_name)
            .unwrap()
            .with_provider_version("3.0.0-alpha.1+ripht.1")
            .unwrap(),
    })
    .unwrap()
}

#[test]
fn lock_records_exact_source_decisions_in_canonical_order() {
    let recipe = recipe("8.5.14");
    let build_lock = lock(
        &recipe,
        provider(),
        vec![
            artifact("zlib", ResolvedArtifactKind::Binary, '2'),
            artifact("php", ResolvedArtifactKind::Source, '1'),
        ],
    )
    .unwrap();

    assert_eq!(build_lock.artifacts()[0].name(), "php");
    assert_eq!(
        build_lock.artifacts()[0].kind(),
        ResolvedArtifactKind::Source
    );
    assert_eq!(
        build_lock.artifacts()[1].kind(),
        ResolvedArtifactKind::Binary
    );
    build_lock.ensure_recipe(&recipe).unwrap();
    assert_eq!(
        RuntimeBuildLock::from_json(&build_lock.to_json().unwrap()).unwrap(),
        build_lock
    );
    let expected = format!(
        concat!(
            "{{\n",
            "  \"schema_version\": 5,\n",
            "  \"recipe_sha256\": \"{}\",\n",
            "  \"provider\": {{\n",
            "    \"provider\": \"static-php-cli\",\n",
            "    \"version\": \"3.0.0-alpha.1+ripht.1\",\n",
            "    \"execution_target\": {{\n",
            "      \"triple\": \"aarch64-apple-darwin\"\n",
            "    }},\n",
            "    \"executable_sha256\": \"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\"\n",
            "  }},\n",
            "  \"built_extensions\": [\n",
            "    {{\n",
            "      \"name\": \"curl\",\n",
            "      \"sources\": [\n",
            "        \"composer\"\n",
            "      ],\n",
            "      \"origin\": \"builtin\",\n",
            "      \"version\": \"8.5.14\",\n",
            "      \"artifact\": null\n",
            "    }},\n",
            "    {{\n",
            "      \"name\": \"igbinary\",\n",
            "      \"sources\": [\n",
            "        \"baseline\"\n",
            "      ],\n",
            "      \"origin\": \"builtin\",\n",
            "      \"version\": \"8.5.14\",\n",
            "      \"artifact\": null\n",
            "    }}\n",
            "  ],\n",
            "  \"artifacts\": [\n",
            "    {{\n",
            "      \"name\": \"php\",\n",
            "      \"kind\": \"source\",\n",
            "      \"representation\": \"file\",\n",
            "      \"location\": \"https://example.com/php.tar.gz\",\n",
            "      \"sha256\": \"1111111111111111111111111111111111111111111111111111111111111111\",\n",
            "      \"replay_sha256\": null\n",
            "    }},\n",
            "    {{\n",
            "      \"name\": \"zlib\",\n",
            "      \"kind\": \"binary\",\n",
            "      \"representation\": \"file\",\n",
            "      \"location\": \"https://example.com/zlib.tar.gz\",\n",
            "      \"sha256\": \"2222222222222222222222222222222222222222222222222222222222222222\",\n",
            "      \"replay_sha256\": null\n",
            "    }}\n",
            "  ]\n",
            "}}"
        ),
        recipe.sha256().unwrap(),
    );
    assert_eq!(build_lock.to_json().unwrap(), expected);
}

#[test]
fn lock_records_directory_tree_and_replay_archive_identities() {
    let recipe = recipe("8.5.14");
    let directory = ResolvedArtifact::new_directory(
        "ext-zstd",
        ResolvedArtifactKind::Source,
        "https://github.com/kjdev/php-ext-zstd",
        "3".repeat(64),
        "4".repeat(64),
    )
    .unwrap();
    let build_lock = lock(
        &recipe,
        provider(),
        vec![
            artifact("php", ResolvedArtifactKind::Source, '1'),
            directory.clone(),
        ],
    )
    .unwrap();
    let artifact = build_lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "ext-zstd")
        .unwrap();

    assert_eq!(artifact, &directory);
    assert_eq!(
        RuntimeBuildLock::from_json(&build_lock.to_json().unwrap()).unwrap(),
        build_lock
    );
    let missing_replay_digest = build_lock.to_json().unwrap().replacen(
        &format!("\"replay_sha256\": \"{}\"", "4".repeat(64)),
        "\"replay_sha256\": null",
        1,
    );
    assert!(matches!(
        RuntimeBuildLock::from_json(&missing_replay_digest).unwrap_err(),
        RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::MissingReplayDigest { .. })
    ));
}

#[test]
fn lock_refuses_another_recipe() {
    let first = recipe("8.5.14");
    let second = recipe("8.5.15");
    let build_lock = lock(
        &first,
        provider(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();

    assert!(matches!(
        build_lock.ensure_recipe(&second).unwrap_err(),
        RuntimeBuildLockRecipeError::DigestMismatch { .. }
    ));
}

#[test]
fn lock_rejects_empty_duplicate_or_noncanonical_artifacts() {
    let recipe = recipe("8.5.14");
    assert!(matches!(
        lock(&recipe, provider(), vec![]).unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::EmptyArtifacts)
    ));

    let duplicate = lock(
        &recipe,
        provider(),
        vec![
            artifact("php", ResolvedArtifactKind::Source, '1'),
            artifact("php", ResolvedArtifactKind::Binary, '2'),
        ],
    )
    .unwrap_err();
    assert!(matches!(
        duplicate,
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::DuplicateArtifact { .. })
    ));

    for (name, location, digest, refusal) in [
        (
            "PHP",
            "https://example.com/php.tar.gz",
            "1".repeat(64),
            "invalid resolved artifact name \"PHP\"",
        ),
        (
            "php",
            " https://example.com/php.tar.gz",
            "1".repeat(64),
            "location must be nonempty",
        ),
        (
            "php",
            "https://example.com/php.tar.gz",
            "A".repeat(64),
            "artifacts[].sha256",
        ),
    ] {
        let error = ResolvedArtifact::new(name, ResolvedArtifactKind::Source, location, digest)
            .unwrap_err();
        assert!(error.to_string().contains(refusal), "{refusal}: {error}");
    }

    let error = ResolvedArtifact::new_directory(
        "ext-zstd",
        ResolvedArtifactKind::Source,
        "https://github.com/kjdev/php-ext-zstd",
        "1".repeat(64),
        "invalid",
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("artifacts[].replay_sha256"),
        "{error}"
    );
}

#[test]
fn lock_json_rejects_unknown_and_noncanonical_fields() {
    let recipe = recipe("8.5.14");
    let build_lock = lock(
        &recipe,
        provider(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();
    let original = serde_json::to_value(&build_lock).unwrap();

    for pointer in ["", "/artifacts/0"] {
        let mut value = original.clone();
        value
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), true.into());
        assert!(matches!(
            RuntimeBuildLock::from_json(&value.to_string()).unwrap_err(),
            RuntimeBuildLockJsonError::Json(_)
        ));
    }

    let mut reversed = original;
    reversed["artifacts"] = serde_json::json!([
        artifact("zlib", ResolvedArtifactKind::Binary, '2'),
        artifact("php", ResolvedArtifactKind::Source, '1'),
    ]);
    assert!(matches!(
        RuntimeBuildLock::from_json(&reversed.to_string()).unwrap_err(),
        RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::ArtifactsNotSorted)
    ));
}

#[test]
fn lock_resolution_enforces_source_policy_and_overrides() {
    let source_only = recipe_with_override(PackageSourcePolicy::SourceOnly);
    assert!(matches!(
        lock(
            &source_only,
            provider(),
            vec![artifact("php", ResolvedArtifactKind::Binary, '1')],
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::BinaryForbidden { .. })
    ));
    assert!(matches!(
        lock(
            &source_only,
            provider(),
            vec![artifact("zlib", ResolvedArtifactKind::Source, '2')],
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::MissingSourceOverride { .. })
    ));

    let prefer_binary = recipe_with_override(PackageSourcePolicy::PreferBinary);
    assert!(matches!(
        lock(
            &prefer_binary,
            provider(),
            vec![artifact("php", ResolvedArtifactKind::Binary, '1')],
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::SourceOverrideKind { .. })
    ));
    let wrong_location = ResolvedArtifact::new(
        "php",
        ResolvedArtifactKind::Source,
        "https://example.com/other.tar.gz",
        "1".repeat(64),
    )
    .unwrap();
    assert!(matches!(
        lock(&prefer_binary, provider(), vec![wrong_location]).unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::SourceOverrideLocation { .. })
    ));
    assert!(matches!(
        lock(
            &prefer_binary,
            provider(),
            vec![artifact("php", ResolvedArtifactKind::Source, '2')],
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::SourceOverrideDigest { .. })
    ));
}

#[test]
fn lock_binds_the_emitted_runtime_profile() {
    let recipe = recipe("8.5.14");
    let build_lock = lock(
        &recipe,
        provider(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();
    let digest = build_lock.sha256().unwrap();
    let matching = profile(
        &recipe,
        digest.clone(),
        recipe.target().clone(),
        "static-php-cli",
    );
    build_lock
        .ensure_runtime_profile(&recipe, &matching)
        .unwrap();

    let wrong_digest = profile(
        &recipe,
        "4".repeat(64),
        recipe.target().clone(),
        "static-php-cli",
    );
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &wrong_digest)
            .unwrap_err(),
        RuntimeBuildLockProfileError::DigestMismatch { .. }
    ));
    let wrong_target = profile(
        &recipe,
        digest.clone(),
        RuntimeTargetTriple::new("x86_64-apple-darwin").unwrap(),
        "static-php-cli",
    );
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &wrong_target)
            .unwrap_err(),
        RuntimeBuildLockProfileError::TargetMismatch
    ));
    let wrong_provider = profile(&recipe, digest, recipe.target().clone(), "another-provider");
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &wrong_provider)
            .unwrap_err(),
        RuntimeBuildLockProfileError::ProviderMismatch
    ));

    let mut wrong_php_json: serde_json::Value =
        serde_json::from_str(&matching.to_json().unwrap()).unwrap();
    wrong_php_json["php_version"] = serde_json::json!("8.5.9");
    let wrong_php = RuntimeProfile::from_json(&wrong_php_json.to_string()).unwrap();
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &wrong_php)
            .unwrap_err(),
        RuntimeBuildLockProfileError::PhpVersionMismatch
    ));

    let mut wrong_extensions_json: serde_json::Value =
        serde_json::from_str(&matching.to_json().unwrap()).unwrap();
    wrong_extensions_json["extensions"] = serde_json::json!([]);
    let wrong_extensions = RuntimeProfile::from_json(&wrong_extensions_json.to_string()).unwrap();
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &wrong_extensions)
            .unwrap_err(),
        RuntimeBuildLockProfileError::ExtensionsMismatch
    ));

    let cli_recipe = RuntimeRecipe::builder(
        "8.5.14",
        recipe.target().clone(),
        recipe.extensions().clone(),
    )
    .sapi(BuildSapi::Cli)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap();
    let cli_lock = lock(
        &cli_recipe,
        provider(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();
    let cli_profile = profile(
        &cli_recipe,
        cli_lock.sha256().unwrap(),
        cli_recipe.target().clone(),
        "static-php-cli",
    );
    assert!(matches!(
        cli_lock
            .ensure_runtime_profile(&cli_recipe, &cli_profile)
            .unwrap_err(),
        RuntimeBuildLockProfileError::SapiMismatch
    ));
}

#[test]
fn lock_records_and_validates_the_provider_extension_closure() {
    let recipe = recipe("8.5.14");
    let resolved = BuiltExtensions::new([
        BuiltExtension::builtin(
            extension_name("curl"),
            [ExtensionSource::Composer],
            Some("8.5.14".to_string()),
        )
        .unwrap(),
        BuiltExtension::builtin(
            extension_name("igbinary"),
            [ExtensionSource::Baseline],
            Some("8.5.14".to_string()),
        )
        .unwrap(),
        BuiltExtension::builtin(
            extension_name("implicit_dependency"),
            [ExtensionSource::Dependency],
            Some("8.5.14".to_string()),
        )
        .unwrap(),
    ])
    .unwrap();
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider(),
        resolved.clone(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();

    assert_eq!(build_lock.built_extensions(), &resolved);
    assert_eq!(
        build_lock
            .built_extensions()
            .iter()
            .map(|extension| extension.name().as_str())
            .collect::<Vec<_>>(),
        vec!["curl", "igbinary", "implicit_dependency"]
    );
    assert_eq!(
        RuntimeBuildLock::from_json(&build_lock.to_json().unwrap()).unwrap(),
        build_lock
    );
    let matching = profile_with_extensions(
        &recipe,
        build_lock.sha256().unwrap(),
        recipe.target().clone(),
        "static-php-cli",
        resolved,
    );
    build_lock
        .ensure_runtime_profile(&recipe, &matching)
        .unwrap();

    let requested_only = profile(
        &recipe,
        build_lock.sha256().unwrap(),
        recipe.target().clone(),
        "static-php-cli",
    );
    assert!(matches!(
        build_lock
            .ensure_runtime_profile(&recipe, &requested_only)
            .unwrap_err(),
        RuntimeBuildLockProfileError::ExtensionsMismatch
    ));

    let incomplete = BuiltExtensions::new([BuiltExtension::builtin(
        extension_name("igbinary"),
        [ExtensionSource::Baseline],
        None,
    )
    .unwrap()])
    .unwrap();
    assert!(matches!(
        RuntimeBuildLock::new(
            &recipe,
            provider(),
            incomplete,
            vec![artifact("php", ResolvedArtifactKind::Source, '1')],
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::MissingRecipeExtension {
            extension,
        }) if extension == "curl"
    ));
}

#[test]
fn lock_json_rejects_prior_schema_and_duplicate_keys() {
    for json in [
        r#"{"schema_version":0}"#,
        r#"{"schema_version":0,"recipe_sha256":false}"#,
        r#"{"schema_version":0,"future_field":true}"#,
        r#"{"schema_version":1}"#,
        r#"{"schema_version":2}"#,
        r#"{"schema_version":3}"#,
        r#"{"schema_version":4}"#,
    ] {
        assert!(matches!(
            RuntimeBuildLock::from_json(json).unwrap_err(),
            RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::UnsupportedSchemaVersion {
                found: 0..=4,
                expected: 5,
            })
        ));
    }

    let recipe = recipe("8.5.14");
    let build_lock = lock(
        &recipe,
        provider(),
        vec![artifact("php", ResolvedArtifactKind::Source, '1')],
    )
    .unwrap();
    let duplicate_top_level = build_lock.to_json().unwrap().replacen(
        "\"recipe_sha256\":",
        "\"recipe_sha256\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\n  \"recipe_sha256\":",
        1,
    );
    assert!(matches!(
        RuntimeBuildLock::from_json(&duplicate_top_level).unwrap_err(),
        RuntimeBuildLockJsonError::Json(_)
    ));
    let duplicate_provider = build_lock.to_json().unwrap().replacen(
        "\"provider\": \"static-php-cli\",",
        "\"provider\": \"static-php-cli\",\n    \"provider\": \"static-php-cli\",",
        1,
    );
    assert!(matches!(
        RuntimeBuildLock::from_json(&duplicate_provider).unwrap_err(),
        RuntimeBuildLockJsonError::Json(_)
    ));

    let file_with_replay_digest = build_lock.to_json().unwrap().replacen(
        "\"replay_sha256\": null",
        &format!("\"replay_sha256\": \"{}\"", "3".repeat(64)),
        1,
    );
    assert!(matches!(
        RuntimeBuildLock::from_json(&file_with_replay_digest).unwrap_err(),
        RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::UnexpectedReplayDigest { .. })
    ));
}

/// Each fixture holds the lock a shipped Unix prefix staged and the digest it recorded.
#[test]
fn staged_unix_locks_reserialize_to_their_recorded_digest() {
    for (php_version, fixture) in [
        (
            "8.4.29",
            include_str!("fixtures/staged-locks/php-8.4.29.json"),
        ),
        (
            "8.5.14",
            include_str!("fixtures/staged-locks/php-8.5.14.json"),
        ),
        (
            "8.6.1",
            include_str!("fixtures/staged-locks/php-8.6.1.json"),
        ),
    ] {
        let staged: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let lock = RuntimeBuildLock::from_json(&staged["build_lock"].to_string()).unwrap();
        let digest = format!("{:x}", Sha256::digest(lock.to_json().unwrap()));

        assert_eq!(
            digest,
            staged["identity"]["build_lock_sha256"].as_str().unwrap(),
            "{php_version}"
        );
    }
}

#[test]
fn an_installed_schema_four_lock_retains_its_canonical_digest() {
    let staged: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/staged-locks/php-8.5.14.json")).unwrap();
    let mut lock = staged["build_lock"].clone();
    lock["schema_version"] = 4.into();
    lock["resolved_extensions"] = lock
        .as_object_mut()
        .unwrap()
        .remove("built_extensions")
        .unwrap();
    let json = lock.to_string();
    assert!(RuntimeBuildLock::from_json(&json).is_err());
    let installed = RuntimeBuildLock::from_installed_json(&json).unwrap();
    assert_eq!(
        installed.sha256().unwrap(),
        "f20198af7ec721ec271299ba1f99901a730a59e349b9c0257db8fc7b1e5e95b0"
    );
}
