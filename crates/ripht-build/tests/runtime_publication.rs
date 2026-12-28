#![cfg(unix)]

use ripht_build::{
    BuildPublicationInputsError, BuildSapi, PackageSourcePolicy, ResolvedArtifact,
    ResolvedArtifactKind, RuntimeBuildLock, RuntimeRecipe, ensure_build_publication_inputs,
};
use ripht_runtime_manifest::{
    BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfile, RuntimeProfileInput,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};

fn recipe() -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap()
}

fn provider(digest: char) -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

fn artifact(name: &str, digest: char) -> ResolvedArtifact {
    ResolvedArtifact::new(
        name,
        ResolvedArtifactKind::Source,
        format!("https://example.com/{name}.tar.gz"),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

fn profile() -> RuntimeProfile {
    RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: "4".repeat(64).into(),
        php_version: "8.5.14".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        extensions: BuiltExtensions::default(),
        artifacts: RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("5".repeat(64), "6".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new("static-php-cli")
            .unwrap()
            .with_provider_version("3.0.0-alpha.1+ripht.1")
            .unwrap(),
    })
    .unwrap()
}

fn license_entry(name: &str, digest: char) -> RuntimeLicenseEntry {
    RuntimeLicenseEntry::new(
        name,
        "MIT",
        format!("{name}_LICENSE.txt"),
        digest.to_string().repeat(64),
    )
    .unwrap()
}

#[test]
fn publication_inputs_require_exact_provider_and_artifact_identity() {
    let recipe = recipe();
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider('1'),
        BuiltExtensions::default(),
        vec![artifact("php", '2'), artifact("zlib", '3')],
    )
    .unwrap();
    let valid = RuntimeLicenseManifest::new(
        &profile(),
        provider('1'),
        vec![license_entry("php", '7'), license_entry("zlib", '8')],
    )
    .unwrap();

    ensure_build_publication_inputs(&build_lock, &valid).unwrap();

    let missing =
        RuntimeLicenseManifest::new(&profile(), provider('1'), vec![license_entry("php", '7')])
            .unwrap();
    assert!(matches!(
        ensure_build_publication_inputs(&build_lock, &missing).unwrap_err(),
        BuildPublicationInputsError::MissingLicenseArtifact { artifact }
            if artifact == "zlib"
    ));

    let extra = RuntimeLicenseManifest::new(
        &profile(),
        provider('1'),
        vec![
            license_entry("curl", '9'),
            license_entry("php", '7'),
            license_entry("zlib", '8'),
        ],
    )
    .unwrap();
    assert!(matches!(
        ensure_build_publication_inputs(&build_lock, &extra).unwrap_err(),
        BuildPublicationInputsError::UnexpectedLicenseArtifact { artifact }
            if artifact == "curl"
    ));

    let foreign_provider = RuntimeLicenseManifest::new(
        &profile(),
        provider('f'),
        vec![license_entry("php", '7'), license_entry("zlib", '8')],
    )
    .unwrap();
    assert!(matches!(
        ensure_build_publication_inputs(&build_lock, &foreign_provider).unwrap_err(),
        BuildPublicationInputsError::ProviderMismatch
    ));
}
