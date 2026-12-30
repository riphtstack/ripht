#![cfg(any(unix, windows))]

use std::fs;
#[cfg(unix)]
use std::fs::{File, FileTimes};
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;

use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifactKind, RuntimeRecipe, static_php_cli,
};
use ripht_runtime_manifest::{ExtensionInputs, ProviderPin, RuntimeTargetTriple};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

mod support;

use support::{host, target_environment, with_source};

const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";
const SPC_COMMIT: &str = "47643b0d7cb79e875d82b77706671ea1cdfcc3c4";

fn zlib_extensions() -> ripht_runtime_manifest::ResolvedExtensions {
    ExtensionInputs {
        baseline: vec!["zlib".to_string()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .unwrap()
}

fn recipe(policy: PackageSourcePolicy) -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(host().0).unwrap(),
        zlib_extensions(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(policy)
    .build()
    .unwrap()
}

fn fixture(root: &Path, duplicate: bool) {
    fixture_for_platform(root, duplicate, host().1);
}

fn fixture_for_platform(root: &Path, duplicate: bool, platform: &str) {
    let host_libc = if target_environment() == "musl" {
        "musl"
    } else {
        "glibc"
    };
    let libc = platform.starts_with("linux-").then_some(host_libc);
    fixture_for_target(root, duplicate, platform, libc);
}

fn fixture_for_target(root: &Path, duplicate: bool, platform: &str, libc: Option<&str>) {
    fs::create_dir_all(root.join("buildroot")).unwrap();
    fs::create_dir_all(root.join("downloads")).unwrap();
    let mut packages = vec![
        json!({"name":"php", "type":"target", "artifact":"php-src"}),
        json!({"name":"zlib", "type":"library", "artifact":"zlib"}),
        json!({"name":"ext-zlib", "type":"php-extension", "artifact":null}),
    ];
    if duplicate {
        packages.push(json!({"name":"zlib-again", "type":"library", "artifact":"zlib"}));
    }
    fs::write(
        root.join("buildroot/build-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema-version": 1,
            "spc-version": "3.0.0-alpha1",
            "target": {"platform": platform, "libc": libc},
            "packages": packages,
            "targets": {"php": {
                "version":"8.5.14",
                "thread-safety":"nts",
                "sapis":["embed"],
                "extensions": {
                    "all":["zlib"],
                    "static":["zlib"],
                    "shared":[]
                }
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(root.join("downloads/php.tar.xz"), b"php source").unwrap();
    fs::write(root.join("downloads/zlib.tar.gz"), b"zlib source").unwrap();
    fs::write(root.join("downloads/zlib.txz"), b"zlib binary").unwrap();

    let mut binary = Map::new();
    binary.insert(
        platform.to_string(),
        json!({
            "cache_type":"archive",
            "filename":"zlib.txz",
            "version":"1.3.2",
            "config":{"repo":"static-php/package-bin"},
            "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\GitHubRelease"
        }),
    );
    fs::write(
        root.join("downloads/.cache.json"),
        serde_json::to_vec_pretty(&json!({
            "php-src": {
                "source": {
                    "cache_type":"archive",
                    "filename":"php.tar.xz",
                    "version":"8.5.14",
                    "config":{"domain":"https://www.php.net"},
                    "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\PhpRelease"
                },
                "binary": []
            },
            "zlib": {
                "source": {
                    "cache_type":"archive",
                    "filename":"zlib.tar.gz",
                    "version":"1.3.2",
                    "config":{"repo":"madler/zlib"},
                    "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\GitHubRelease"
                },
                "binary": Value::Object(binary)
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn use_directory_backed_zlib_source(root: &Path) {
    let cache_path = root.join("downloads/.cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    cache["zlib"]["source"] = json!({
        "cache_type":"directory",
        "dirname":"zlib-src",
        "version":"1.3.2",
        "config":{"repo":"madler/zlib"},
        "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\GitHubRelease"
    });
    fs::write(cache_path, serde_json::to_vec_pretty(&cache).unwrap()).unwrap();
    fs::create_dir_all(root.join("downloads/zlib-src/subdirectory")).unwrap();
    fs::write(
        root.join("downloads/zlib-src/subdirectory/source.c"),
        b"zlib source",
    )
    .unwrap();
}

fn windows_recipe(policy: PackageSourcePolicy) -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(WINDOWS_TARGET).unwrap(),
        zlib_extensions(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(policy)
    .build()
    .unwrap()
}

fn windows_source_pin() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        format!("3.0.0-alpha1+source.{SPC_COMMIT}"),
        RuntimeTargetTriple::new(WINDOWS_TARGET).unwrap(),
        "e".repeat(64),
    )
    .unwrap()
}

/// A Windows run whose ICU, as Static PHP CLI hosts it for Windows, has a binary
/// and no source, and whose zlib binary exists only for Linux.
fn windows_fixture_with_hosted_icu(root: &Path) {
    fixture_for_target(root, false, "windows-x86_64", None);
    let manifest_path = root.join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["packages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"icu", "type":"library", "artifact":"icu"}));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let cache_path = root.join("downloads/.cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    let zlib_binary = cache["zlib"]["binary"]["windows-x86_64"].take();
    cache["zlib"]["binary"] = json!({ "linux-x86_64": zlib_binary });
    cache["icu"] = json!({
        "binary": {
            "windows-x86_64": {
                "cache_type":"archive",
                "filename":"icu-static-windows-x64.zip",
                "version":"74.2",
                "config":{"url":"https://dl.static-php.dev/static-php-cli/deps/icu-static-windows-x64/icu-static-windows-x64.zip"},
                "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\Url"
            }
        }
    });
    fs::write(&cache_path, serde_json::to_vec_pretty(&cache).unwrap()).unwrap();
    fs::write(
        root.join("downloads/icu-static-windows-x64.zip"),
        b"icu binary",
    )
    .unwrap();
}

#[test]
fn a_windows_run_binds_a_source_build_lock() {
    let workspace = tempdir().unwrap();
    fixture_for_target(workspace.path(), false, "windows-x86_64", None);
    let recipe = windows_recipe(PackageSourcePolicy::SourceOnly);

    let output = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let lock = static_php_cli::source_build_lock(&recipe, output, windows_source_pin()).unwrap();

    lock.ensure_recipe(&recipe).unwrap();
    assert_eq!(lock.provider(), &windows_source_pin());
    assert_eq!(
        lock.artifacts()
            .iter()
            .map(|artifact| (artifact.name(), artifact.kind()))
            .collect::<Vec<_>>(),
        [
            ("php-src", ResolvedArtifactKind::Source),
            ("zlib", ResolvedArtifactKind::Source)
        ]
    );
}

#[test]
fn a_prefer_binary_windows_lock_takes_only_the_hosted_icu_as_a_binary() {
    let workspace = tempdir().unwrap();
    windows_fixture_with_hosted_icu(workspace.path());
    let recipe = windows_recipe(PackageSourcePolicy::PreferBinary);

    let output = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let lock = static_php_cli::source_build_lock(&recipe, output, windows_source_pin()).unwrap();

    lock.ensure_recipe(&recipe).unwrap();
    assert_eq!(
        lock.artifacts()
            .iter()
            .map(|artifact| (artifact.name(), artifact.kind()))
            .collect::<Vec<_>>(),
        [
            ("icu", ResolvedArtifactKind::Binary),
            ("php-src", ResolvedArtifactKind::Source),
            ("zlib", ResolvedArtifactKind::Source)
        ]
    );
    assert!(matches!(
        static_php_cli::read_output(
            &windows_recipe(PackageSourcePolicy::SourceOnly),
            workspace.path()
        )
        .unwrap_err(),
        static_php_cli::OutputReadError::MissingResolvedInput { artifact, .. } if artifact == "icu"
    ));
}

#[test]
fn a_windows_build_tool_is_pinned_by_digest() {
    let workspace = tempdir().unwrap();
    windows_fixture_with_hosted_icu(workspace.path());
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["packages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"meson", "type":"tool", "artifact":"meson"}));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let cache_path = workspace.path().join("downloads/.cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    cache["meson"] = json!({
        "binary": {
            "windows-x86_64": {
                "cache_type":"file",
                "filename":"meson-1.11.1-py3-none-any.whl",
                "config":{"url":"https://github.com/mesonbuild/meson/releases/download/1.11.1/meson-1.11.1-py3-none-any.whl"},
                "downloader":"StaticPHP\\Artifact\\Downloader\\Type\\Url"
            }
        }
    });
    fs::write(&cache_path, serde_json::to_vec_pretty(&cache).unwrap()).unwrap();
    fs::write(
        workspace
            .path()
            .join("downloads/meson-1.11.1-py3-none-any.whl"),
        b"meson wheel",
    )
    .unwrap();
    let recipe = windows_recipe(PackageSourcePolicy::PreferBinary);

    let output = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let lock = static_php_cli::source_build_lock(&recipe, output, windows_source_pin()).unwrap();

    lock.ensure_recipe(&recipe).unwrap();
    let wheel = lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "meson")
        .unwrap();
    assert_eq!(serde_json::to_value(wheel).unwrap()["kind"], "tool");
    assert_eq!(
        wheel.sha256(),
        "1dff2efd7a7166b90c37a9fce53b0b37404e9ad68b5a2a7266710f6cdb608fda"
    );
}

#[test]
fn musl_provider_output_validates_a_musl_runtime_recipe() {
    let workspace = tempdir().unwrap();
    fixture_for_target(workspace.path(), false, "linux-x86_64", Some("musl"));
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        zlib_extensions(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::SourceOnly)
    .build()
    .unwrap();

    let output = static_php_cli::read_output(&recipe, workspace.path()).unwrap();

    assert_eq!(output.target().as_str(), "x86_64-unknown-linux-musl");
}

#[test]
fn a_linux_recipe_requires_the_libc_the_run_recorded() {
    let recipe = |triple: &str| {
        RuntimeRecipe::builder(
            "8.5.14",
            RuntimeTargetTriple::new(triple).unwrap(),
            zlib_extensions(),
        )
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap()
    };
    for (triple, libc, accepted) in [
        ("x86_64-unknown-linux-gnu", Some("glibc"), true),
        ("x86_64-unknown-linux-gnu", Some("musl"), false),
        ("x86_64-unknown-linux-gnu", None, false),
        ("x86_64-unknown-linux-musl", Some("musl"), true),
        ("x86_64-unknown-linux-musl", Some("glibc"), false),
    ] {
        let workspace = tempdir().unwrap();
        fixture_for_target(workspace.path(), false, "linux-x86_64", libc);
        let result = static_php_cli::read_output(&recipe(triple), workspace.path());
        if accepted {
            assert_eq!(result.unwrap().target().as_str(), triple);
        } else {
            assert!(
                matches!(
                    result,
                    Err(static_php_cli::OutputReadError::LibcMismatch { .. })
                ),
                "{triple} {libc:?}: {result:?}"
            );
        }
    }
}

#[test]
fn output_uses_exact_manifest_artifacts_and_resolution_policy() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);

    let output =
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap();

    assert_eq!(output.provider_version(), "3.0.0-alpha1");
    assert_eq!(output.php_version(), "8.5.14");
    assert_eq!(
        output
            .built_extensions()
            .iter()
            .map(|extension| (extension.name().as_str(), extension.sources()))
            .collect::<Vec<_>>(),
        vec![(
            "zlib",
            &[ripht_runtime_manifest::ExtensionSource::Baseline][..]
        )]
    );
    assert_eq!(output.artifacts().len(), 2);
    assert_eq!(output.artifacts()[0].name(), "php-src");
    assert_eq!(output.artifacts()[0].kind(), ResolvedArtifactKind::Source);
    assert_eq!(output.artifacts()[1].name(), "zlib");
    assert_eq!(output.artifacts()[1].kind(), ResolvedArtifactKind::Binary);
    assert_eq!(
        output.artifacts()[1].location(),
        "https://github.com/static-php/package-bin"
    );
}

#[test]
fn a_source_run_binds_its_output_to_the_named_source() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let recipe = recipe(PackageSourcePolicy::PreferBinary);
    let read = || static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let pin = |version: &str| {
        ProviderPin::new(
            "static-php-cli",
            version,
            recipe.target().clone(),
            "e".repeat(64),
        )
        .unwrap()
    };

    let lock = static_php_cli::source_build_lock(&recipe, read(), pin("3.0.0-alpha1")).unwrap();
    assert_eq!(lock.provider(), &pin("3.0.0-alpha1"));
    assert_eq!(lock.artifacts()[0].name(), "php-src");
    lock.ensure_recipe(&recipe).unwrap();

    let commit = "47643b0d7cb79e875d82b77706671ea1cdfcc3c4";
    let from_source = static_php_cli::source_build_lock(
        &recipe,
        read(),
        pin(&format!("3.0.0-alpha1+source.{commit}")),
    )
    .unwrap();
    assert!(from_source.provider().version().ends_with(commit));

    assert!(matches!(
        static_php_cli::source_build_lock(&recipe, read(), pin("3.0.0-alpha2")),
        Err(static_php_cli::OutputError::ProviderVersionMismatch { .. })
    ));
    let other = RuntimeRecipe::builder("8.5.14", recipe.target().clone(), zlib_extensions())
        .sapi(BuildSapi::Embed)
        .build()
        .unwrap();
    assert!(matches!(
        static_php_cli::source_build_lock(&other, read(), pin("3.0.0-alpha1")),
        Err(static_php_cli::OutputError::RecipeMismatch)
    ));
}

#[test]
fn source_only_policy_ignores_a_cached_binary() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);

    let output =
        static_php_cli::read_output(&recipe(PackageSourcePolicy::SourceOnly), workspace.path())
            .unwrap();

    assert_eq!(output.artifacts()[1].kind(), ResolvedArtifactKind::Source);
    assert_eq!(
        output.artifacts()[1].location(),
        "https://github.com/madler/zlib"
    );
}

#[test]
fn git_sources_record_the_commit_and_omit_checkout_metadata() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    use_directory_backed_zlib_source(workspace.path());
    let downloads = workspace.path().join("downloads");
    let path = downloads.join(".cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cache["zlib"]["source"]["cache_type"] = json!("git");
    cache["zlib"]["source"]["hash"] = json!("f2a55b34e5def35c377ef4cb858e43a189c05b2a");
    fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
    let recipe = recipe(PackageSourcePolicy::SourceOnly);
    let read = || static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let first = read();
    fs::create_dir(downloads.join("zlib-src/.git")).unwrap();
    fs::write(downloads.join("zlib-src/.git/index"), "timestamp").unwrap();
    let second = read();
    assert_eq!(first.artifacts(), second.artifacts());
    let zlib = second
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();
    assert_eq!(
        serde_json::to_value(zlib).unwrap()["source_commit"],
        "f2a55b34e5def35c377ef4cb858e43a189c05b2a"
    );
}

#[test]
fn directory_backed_output_records_stable_tree_and_replay_archive_identities() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    use_directory_backed_zlib_source(workspace.path());
    let recipe = recipe(PackageSourcePolicy::SourceOnly);

    let first = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    fs::write(
        workspace
            .path()
            .join("downloads/zlib-src/subdirectory/source.c"),
        b"zlib source",
    )
    .unwrap();
    let second = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let first = first
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();
    let second = second
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();

    assert_eq!(first, second);
    assert_eq!(
        serde_json::to_value(first).unwrap()["representation"],
        "directory"
    );
}

/// A backup that puts back the times of a directory it has read moves the change time.
#[cfg(unix)]
#[test]
fn output_is_read_while_another_program_puts_back_directory_times() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let recipe = recipe(PackageSourcePolicy::SourceOnly);
    let directories = ["", "buildroot", "downloads"].map(|directory| {
        let directory = File::open(workspace.path().join(directory)).unwrap();
        let metadata = directory.metadata().unwrap();
        let times = FileTimes::new()
            .set_accessed(metadata.accessed().unwrap())
            .set_modified(metadata.modified().unwrap());

        (directory, times)
    });
    let (started, running) = mpsc::channel();
    let finished = AtomicBool::new(false);

    let refused = thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                for (directory, times) in &directories {
                    directory.set_times(*times).unwrap();
                }
                let _ = started.send(());
            }
        });
        running.recv().unwrap();
        let refused =
            (0..50).find_map(|_| static_php_cli::read_output(&recipe, workspace.path()).err());
        finished.store(true, Ordering::Relaxed);

        refused
    });

    assert!(refused.is_none(), "{refused:?}");
}

#[test]
fn source_override_restores_declared_provenance_after_local_staging() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let source = b"zlib source";
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(host().0).unwrap(),
        zlib_extensions(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::SourceOnly)
    .build()
    .unwrap();
    let recipe = with_source(
        &recipe,
        "zlib",
        "https://example.com/reviewed-zlib.tar.gz",
        &format!("{:x}", Sha256::digest(source)),
    );

    let output = static_php_cli::read_output(&recipe, workspace.path()).unwrap();
    let zlib = output
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();
    assert_eq!(zlib.location(), "https://example.com/reviewed-zlib.tar.gz");

    fs::write(workspace.path().join("downloads/zlib.tar.gz"), b"other").unwrap();
    assert!(matches!(
        static_php_cli::read_output(&recipe, workspace.path()).unwrap_err(),
        static_php_cli::OutputReadError::SourceOverrideDigestMismatch { .. }
    ));
}

#[test]
fn output_of_another_manifest_schema_is_refused() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["schema-version"] = json!(2);
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path()),
        Err(static_php_cli::OutputReadError::UnsupportedManifestSchema { found: 2, .. })
    ));
}

#[test]
fn output_rejects_target_duplicates_and_missing_cache_entries() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["target"]["platform"] = Value::String("foreign-target".to_string());
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::TargetMismatch { .. }
    ));

    fixture(workspace.path(), true);
    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::DuplicateArtifact { .. }
    ));

    fixture(workspace.path(), false);
    let cache_path = workspace.path().join("downloads/.cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    cache.as_object_mut().unwrap().remove("zlib");
    fs::write(cache_path, serde_json::to_vec_pretty(&cache).unwrap()).unwrap();
    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::MissingCacheEntry { .. }
    ));
}

#[test]
fn output_requires_every_recipe_selection() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(host().0).unwrap(),
        zlib_extensions(),
    )
    .sapi(BuildSapi::Embed)
    .package("brotli")
    .build()
    .unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe, workspace.path()).unwrap_err(),
        static_php_cli::OutputReadError::MissingRecipeSelection {
            kind: "package",
            ..
        }
    ));
}

#[test]
fn output_requires_the_static_php_target_contract() {
    let workspace = tempdir().unwrap();
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");

    for (pointer, replacement, refusal) in [
        ("/targets/php/version", json!("8.5.9"), "8.5.9"),
        ("/targets/php/thread-safety", json!("zts"), "zts"),
        ("/targets/php/sapis", json!(["cli"]), "embed"),
        ("/targets/php/extensions/static", json!([]), "zlib"),
        ("/targets/php/extensions/shared", json!(["zlib"]), "shared"),
        (
            "/targets/php/extensions/all",
            json!(["zlib", "curl"]),
            "curl",
        ),
        ("/packages/2/type", json!("library"), "zlib"),
    ] {
        fixture(workspace.path(), false);
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        *manifest.pointer_mut(pointer).unwrap() = replacement;
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let error = static_php_cli::read_output(
            &recipe(PackageSourcePolicy::PreferBinary),
            workspace.path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains(refusal), "{pointer}: {error}");
    }
}

#[test]
fn output_accepts_and_records_implicit_static_dependencies() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["targets"]["php"]["extensions"]["all"] = json!(["curl", "zlib"]);
    manifest["targets"]["php"]["extensions"]["static"] = json!(["curl", "zlib"]);
    manifest["packages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"ext-curl", "type":"php-extension", "artifact":null}));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let selected_recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(host().0).unwrap(),
        ExtensionInputs {
            baseline: vec!["zlib".into()],
            composer_required: vec!["ext-zlib".into()],
            explicit_additions: vec![],
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap();

    let output = static_php_cli::read_output(&selected_recipe, workspace.path()).unwrap();

    assert_eq!(
        output
            .built_extensions()
            .iter()
            .map(|extension| (extension.name().as_str(), extension.sources()))
            .collect::<Vec<_>>(),
        vec![
            (
                "curl",
                &[ripht_runtime_manifest::ExtensionSource::Dependency][..]
            ),
            (
                "zlib",
                &[
                    ripht_runtime_manifest::ExtensionSource::Baseline,
                    ripht_runtime_manifest::ExtensionSource::Composer,
                ][..]
            ),
        ]
    );
}

#[test]
fn output_rejects_a_missing_requested_static_extension() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let manifest_path = workspace.path().join("buildroot/build-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["targets"]["php"]["extensions"]["all"] = json!([]);
    manifest["targets"]["php"]["extensions"]["static"] = json!([]);
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::MissingRecipeExtension { extension }
            if extension == "zlib"
    ));
}

#[cfg(unix)]
#[test]
fn output_rejects_symlinked_resolved_bytes() {
    use std::os::unix::fs::symlink;

    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let archive = workspace.path().join("downloads/php.tar.xz");
    fs::remove_file(&archive).unwrap();
    symlink("zlib.tar.gz", &archive).unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::UnsafePath { .. }
    ));
}

#[test]
fn output_rejects_hard_linked_resolved_bytes() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let archive = workspace.path().join("downloads/php.tar.xz");
    fs::hard_link(&archive, workspace.path().join("downloads/alias.tar.xz")).unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::UnsafePath { .. }
    ));
}

#[cfg(unix)]
#[test]
fn output_rejects_a_symlinked_downloads_directory() {
    use std::os::unix::fs::symlink;

    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    let relocated = workspace.path().join("relocated-downloads");
    fs::rename(workspace.path().join("downloads"), &relocated).unwrap();
    symlink("relocated-downloads", workspace.path().join("downloads")).unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::PreferBinary), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::UnsafePath { .. }
    ));
}

#[cfg(unix)]
#[test]
fn output_normalizes_a_relative_in_tree_file_symlink() {
    use std::os::unix::fs::symlink;

    let linked = tempdir().unwrap();
    fixture(linked.path(), false);
    use_directory_backed_zlib_source(linked.path());
    fs::create_dir(linked.path().join("downloads/zlib-src/zstd")).unwrap();
    fs::write(
        linked.path().join("downloads/zlib-src/zstd/LICENSE"),
        b"zstd license",
    )
    .unwrap();
    fs::create_dir_all(
        linked
            .path()
            .join("downloads/zlib-src/zstd/tests/cli-tests/bin"),
    )
    .unwrap();
    fs::write(
        linked
            .path()
            .join("downloads/zlib-src/zstd/tests/cli-tests/bin/zstd"),
        b"zstd test executable",
    )
    .unwrap();
    symlink(
        "zstd/LICENSE",
        linked.path().join("downloads/zlib-src/LICENSE-zstd"),
    )
    .unwrap();
    for name in ["unzstd", "zstdcat"] {
        symlink(
            "zstd",
            linked
                .path()
                .join("downloads/zlib-src/zstd/tests/cli-tests/bin")
                .join(name),
        )
        .unwrap();
    }

    let materialized = tempdir().unwrap();
    fixture(materialized.path(), false);
    use_directory_backed_zlib_source(materialized.path());
    fs::create_dir(materialized.path().join("downloads/zlib-src/zstd")).unwrap();
    fs::write(
        materialized.path().join("downloads/zlib-src/zstd/LICENSE"),
        b"zstd license",
    )
    .unwrap();
    fs::create_dir_all(
        materialized
            .path()
            .join("downloads/zlib-src/zstd/tests/cli-tests/bin"),
    )
    .unwrap();
    for name in ["zstd", "unzstd", "zstdcat"] {
        fs::write(
            materialized
                .path()
                .join("downloads/zlib-src/zstd/tests/cli-tests/bin")
                .join(name),
            b"zstd test executable",
        )
        .unwrap();
    }
    fs::write(
        materialized.path().join("downloads/zlib-src/LICENSE-zstd"),
        b"zstd license",
    )
    .unwrap();

    let linked =
        static_php_cli::read_output(&recipe(PackageSourcePolicy::SourceOnly), linked.path())
            .unwrap();
    let materialized = static_php_cli::read_output(
        &recipe(PackageSourcePolicy::SourceOnly),
        materialized.path(),
    )
    .unwrap();
    let linked = linked
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();
    let materialized = materialized
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "zlib")
        .unwrap();

    assert_eq!(linked, materialized);
}

#[cfg(unix)]
#[test]
fn output_rejects_symlink_escape_absolute_cycle_and_directory_targets() {
    use std::os::unix::fs::symlink;

    for (target, refusal) in [
        ("../outside", "output path"),
        ("/etc/passwd", "a path led outside of the filesystem"),
        ("subdirectory", "zlib-src/subdirectory"),
    ] {
        let workspace = tempdir().unwrap();
        fixture(workspace.path(), false);
        use_directory_backed_zlib_source(workspace.path());
        fs::write(workspace.path().join("downloads/outside"), b"outside").unwrap();
        symlink(target, workspace.path().join("downloads/zlib-src/alias")).unwrap();

        let error =
            static_php_cli::read_output(&recipe(PackageSourcePolicy::SourceOnly), workspace.path())
                .unwrap_err();
        assert!(error.to_string().contains(refusal), "{target}: {error}");
    }

    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    use_directory_backed_zlib_source(workspace.path());
    symlink("second", workspace.path().join("downloads/zlib-src/first")).unwrap();
    symlink("first", workspace.path().join("downloads/zlib-src/second")).unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::SourceOnly), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::UnsafePath { .. }
    ));
}

#[test]
fn output_rejects_a_hard_link_in_a_directory_backed_source() {
    let workspace = tempdir().unwrap();
    fixture(workspace.path(), false);
    use_directory_backed_zlib_source(workspace.path());
    let source = workspace
        .path()
        .join("downloads/zlib-src/subdirectory/source.c");
    fs::hard_link(
        &source,
        workspace
            .path()
            .join("downloads/zlib-src/subdirectory/alias.c"),
    )
    .unwrap();

    assert!(matches!(
        static_php_cli::read_output(&recipe(PackageSourcePolicy::SourceOnly), workspace.path())
            .unwrap_err(),
        static_php_cli::OutputReadError::UnsafePath { .. }
    ));
}
