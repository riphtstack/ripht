#![cfg(any(unix, windows))]

use std::fs;
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe, static_php_cli,
};
use ripht_runtime_manifest::{
    BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeProfile, RuntimeProfileInput, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple,
    ThreadModel,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";

struct Fixture {
    root: TempDir,
    build_lock: RuntimeBuildLock,
    profile: RuntimeProfile,
}

impl Fixture {
    fn new() -> Self {
        let target = RuntimeTargetTriple::new(host_target()).unwrap();
        let recipe = RuntimeRecipe::builder(
            "8.5.14",
            target.clone(),
            ExtensionInputs::new().resolve().unwrap(),
        )
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();
        let provider = ProviderPin::new(
            "static-php-cli",
            PROVIDER_VERSION,
            target.clone(),
            "1".repeat(64),
        )
        .unwrap();
        let build_lock = RuntimeBuildLock::new(
            &recipe,
            provider,
            BuiltExtensions::default(),
            vec![artifact("php-src", '2'), artifact("zlib", '3')],
        )
        .unwrap();
        let profile = RuntimeProfile::new(RuntimeProfileInput {
            runtime_fingerprint: "sha256:runtime".into(),
            build_lock_sha256: build_lock.sha256().unwrap(),
            php_version: "8.5.14".into(),
            sapi: RuntimeSapi::Embed,
            thread_model: ThreadModel::Nts,
            target,
            extensions: BuiltExtensions::default(),
            artifacts: RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
            artifact_digests: RuntimeArtifactDigests::new("4".repeat(64), "5".repeat(64)).unwrap(),
            provenance: RuntimeProvenance::new("static-php-cli")
                .unwrap()
                .with_provider_version(PROVIDER_VERSION)
                .unwrap(),
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("provider")).unwrap();

        Self {
            root,
            build_lock,
            profile,
        }
    }

    fn provider(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap().join("provider")
    }

    fn destination(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap().join("notices")
    }

    fn write_valid_export(&self) {
        write_summary(
            &self.provider(),
            json!({
                "php-src": {"license": "PHP-3.01", "dumped-at": null},
                "zlib": {"license": "Zlib", "dumped-at": {"ignored": true}}
            }),
        );
        fs::write(
            self.provider().join("php-src_LICENSE.txt"),
            b"PHP license\n",
        )
        .unwrap();
        fs::write(self.provider().join("zlib_LICENSE.txt"), b"zlib license\n").unwrap();
    }
}

fn host_target() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test target"),
    }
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

fn write_summary(root: &Path, artifacts: Value) {
    fs::write(
        root.join("SUMMARY.json"),
        serde_json::to_vec_pretty(&json!({
            "artifacts": artifacts,
            "summary": {
                "last-updated": "stale and intentionally ignored",
                "total-artifacts": 999,
                "license-types": {"wrong": ["stale"]}
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn import_binds_sorted_artifacts_and_copies_only_verified_notices() {
    let fixture = Fixture::new();
    fixture.write_valid_export();

    let manifest = static_php_cli::ingest_licenses(
        &fixture.build_lock,
        &fixture.profile,
        &fixture.provider(),
        &fixture.destination(),
    )
    .unwrap();

    assert_eq!(manifest.provider(), fixture.build_lock.provider());
    assert_eq!(manifest.artifacts().len(), 2);
    assert_eq!(manifest.artifacts()[0].artifact(), "php-src");
    assert_eq!(manifest.artifacts()[0].license(), "PHP-3.01");
    assert_eq!(manifest.artifacts()[1].artifact(), "zlib");
    assert_eq!(
        fs::read_dir(fixture.destination()).unwrap().count(),
        manifest.artifacts().len()
    );
    manifest
        .ensure_notices(&fixture.profile, &fixture.destination())
        .unwrap();
}

#[test]
fn several_notices_of_one_artifact_are_joined_in_index_order() {
    let fixture = Fixture::new();
    fixture.write_valid_export();
    fs::remove_file(fixture.provider().join("zlib_LICENSE.txt")).unwrap();
    let texts = (0..11).map(|index| format!("license {index}\n"));
    for (index, text) in texts.clone().enumerate() {
        fs::write(
            fixture.provider().join(format!("zlib_LICENSE_{index}.txt")),
            text,
        )
        .unwrap();
    }

    let manifest = static_php_cli::ingest_licenses(
        &fixture.build_lock,
        &fixture.profile,
        &fixture.provider(),
        &fixture.destination(),
    )
    .unwrap();

    let notice = manifest.artifacts()[1].notice().as_str();
    assert_eq!(notice, "zlib_LICENSE.txt");
    assert_eq!(
        fs::read_to_string(fixture.destination().join(notice)).unwrap(),
        texts.collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn import_rejects_missing_unexpected_and_duplicate_summary_artifacts() {
    let missing = Fixture::new();
    write_summary(
        &missing.provider(),
        json!({"php-src": {"license": "PHP-3.01"}}),
    );
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &missing.build_lock,
            &missing.profile,
            &missing.provider(),
            &missing.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::MissingArtifact { artifact } if artifact == "zlib"
    ));

    let unexpected = Fixture::new();
    write_summary(
        &unexpected.provider(),
        json!({
            "php-src": {"license": "PHP-3.01"},
            "sqlite": {"license": "Public Domain"},
            "zlib": {"license": "Zlib"}
        }),
    );
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &unexpected.build_lock,
            &unexpected.profile,
            &unexpected.provider(),
            &unexpected.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnexpectedArtifact { artifact } if artifact == "sqlite"
    ));

    let duplicate = Fixture::new();
    fs::write(
        duplicate.provider().join("SUMMARY.json"),
        r#"{"artifacts":{"php-src":{"license":"PHP-3.01"},"php-src":{"license":"PHP-3.01"},"zlib":{"license":"Zlib"}},"summary":{}}"#,
    )
    .unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &duplicate.build_lock,
            &duplicate.profile,
            &duplicate.provider(),
            &duplicate.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::DuplicateArtifact { artifact } if artifact == "php-src"
    ));
}

#[test]
fn import_rejects_missing_empty_and_stale_notice_files() {
    let missing = Fixture::new();
    missing.write_valid_export();
    fs::remove_file(missing.provider().join("zlib_LICENSE.txt")).unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &missing.build_lock,
            &missing.profile,
            &missing.provider(),
            &missing.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::MissingNotice { .. }
    ));

    let empty = Fixture::new();
    empty.write_valid_export();
    fs::write(empty.provider().join("zlib_LICENSE.txt"), b"").unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &empty.build_lock,
            &empty.profile,
            &empty.provider(),
            &empty.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::EmptyNotice { .. }
    ));

    let stale = Fixture::new();
    stale.write_valid_export();
    fs::write(stale.provider().join("sqlite_LICENSE.txt"), b"stale").unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &stale.build_lock,
            &stale.profile,
            &stale.provider(),
            &stale.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnexpectedProviderFile { .. }
    ));

    // static-php-cli numbers the files only when an artifact has several.
    let incomplete = Fixture::new();
    incomplete.write_valid_export();
    fs::rename(
        incomplete.provider().join("zlib_LICENSE.txt"),
        incomplete.provider().join("zlib_LICENSE_0.txt"),
    )
    .unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &incomplete.build_lock,
            &incomplete.profile,
            &incomplete.provider(),
            &incomplete.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::MissingNotice { path }
            if path.ends_with("zlib_LICENSE_1.txt")
    ));

    let repeated = Fixture::new();
    repeated.write_valid_export();
    fs::write(repeated.provider().join("zlib_LICENSE_0.txt"), b"stale").unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &repeated.build_lock,
            &repeated.profile,
            &repeated.provider(),
            &repeated.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnexpectedProviderFile { path }
            if path.ends_with("zlib_LICENSE_0.txt")
    ));
}

#[cfg(unix)]
#[test]
fn import_rejects_symlinked_notices() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    fixture.write_valid_export();
    let notice = fixture.provider().join("zlib_LICENSE.txt");
    fs::remove_file(&notice).unwrap();
    symlink("php-src_LICENSE.txt", &notice).unwrap();

    assert!(matches!(
        static_php_cli::ingest_licenses(
            &fixture.build_lock,
            &fixture.profile,
            &fixture.provider(),
            &fixture.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnsafeProviderPath { .. }
    ));
}

#[test]
fn import_rejects_hard_linked_summary_and_notices() {
    let summary = Fixture::new();
    summary.write_valid_export();
    let summary_path = summary.provider().join("SUMMARY.json");
    let summary_alias = summary.root.path().join("summary-alias.json");
    fs::hard_link(&summary_path, &summary_alias).unwrap();

    assert!(matches!(
        static_php_cli::ingest_licenses(
            &summary.build_lock,
            &summary.profile,
            &summary.provider(),
            &summary.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnsafeProviderPath { .. }
    ));

    let notice = Fixture::new();
    notice.write_valid_export();
    let notice_path = notice.provider().join("zlib_LICENSE.txt");
    let notice_alias = notice.root.path().join("notice-alias.txt");
    fs::hard_link(&notice_path, &notice_alias).unwrap();

    assert!(matches!(
        static_php_cli::ingest_licenses(
            &notice.build_lock,
            &notice.profile,
            &notice.provider(),
            &notice.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::UnsafeProviderPath { .. }
    ));
}

#[test]
fn import_rejects_foreign_profile_and_existing_destination() {
    let fixture = Fixture::new();
    fixture.write_valid_export();
    let foreign_profile = RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: "f".repeat(64),
        php_version: "8.5.14".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new(host_target()).unwrap(),
        extensions: BuiltExtensions::default(),
        artifacts: RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("4".repeat(64), "5".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new("static-php-cli")
            .unwrap()
            .with_provider_version(PROVIDER_VERSION)
            .unwrap(),
    })
    .unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &fixture.build_lock,
            &foreign_profile,
            &fixture.provider(),
            &fixture.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::BuildLockMismatch { .. }
    ));

    fs::create_dir(fixture.destination()).unwrap();
    assert!(matches!(
        static_php_cli::ingest_licenses(
            &fixture.build_lock,
            &fixture.profile,
            &fixture.provider(),
            &fixture.destination(),
        )
        .unwrap_err(),
        static_php_cli::LicenseError::DestinationExists { .. }
    ));
}
