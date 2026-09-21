//! The runtime generation fixture shared by the `ripht-cli` command tests.
//!
//! Each test binary that includes this module uses a subset of it.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

use ripht::advanced::build::{
    REQUIRED_PHP_HEADERS, RuntimeActivationMode, RuntimeStore, RuntimeStoreError,
};
use ripht::advanced::runtime::{RuntimeBundle, RuntimeBundleError};
use ripht::build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeGenerationId, RuntimeRecipe,
};
use ripht::runtime::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests,
    RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfileMetadata,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A temporary directory that can be removed after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` alone cannot delete it. Drop
/// restores write access to every directory first.
pub struct TempDirectory(TempDir);

impl TempDirectory {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = make_directories_writable(self.0.path());
    }
}

pub fn tempdir() -> io::Result<TempDirectory> {
    tempfile::tempdir().map(TempDirectory)
}

fn make_directories_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if !metadata.is_dir() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    for entry in fs::read_dir(path)? {
        make_directories_writable(&entry?.path())?;
    }

    Ok(())
}

/// The structural check `ripht` applies to every generation: it loads as a runtime bundle.
pub fn load_bundle(path: &Path) -> Result<(), RuntimeBundleError> {
    RuntimeBundle::load(path).map(|_| ())
}

pub type FixtureStore = RuntimeStore<fn(&Path) -> Result<(), RuntimeBundleError>>;

pub fn open_store(root: &Path) -> Result<FixtureStore, RuntimeStoreError<RuntimeBundleError>> {
    let validator: fn(&Path) -> Result<(), RuntimeBundleError> = load_bundle;

    RuntimeStore::open(root, validator)
}

/// Builds a generation with `write` in a scratch directory and installs it into
/// the store at `store` through a real [`RuntimeStore`], so the result is a
/// content-addressed, frozen generation.
pub fn install_generation<E: Debug + std::fmt::Display>(
    store: &Path,
    validator: impl Fn(&Path) -> Result<(), E>,
    activation: Option<RuntimeActivationMode>,
    write: impl FnOnce(&Path),
) -> RuntimeGenerationId {
    let source = tempfile::tempdir().unwrap();

    write(source.path());
    fs::create_dir_all(store).unwrap();

    RuntimeStore::open(store, validator)
        .unwrap()
        .install(source.path(), activation)
        .unwrap()
        .generation
}

/// Installs the generation `write` builds and makes it current.
pub fn install_current_generation(store: &Path, write: impl FnOnce(&Path)) -> RuntimeGenerationId {
    install_generation(
        store,
        load_bundle,
        Some(RuntimeActivationMode::ReplaceCurrent),
        write,
    )
}

/// Installs the generation `write` builds and leaves `current` alone.
pub fn install_unselected_generation(
    store: &Path,
    write: impl FnOnce(&Path),
) -> RuntimeGenerationId {
    install_generation(store, load_bundle, None, write)
}

/// A generation whose tree digest depends on `variant`.
pub fn write_variant_bundle(root: &Path, variant: &str) {
    write_bundle_with_baseline(root, &[]);
    fs::write(root.join("variant"), variant).unwrap();
}

pub fn json_report(output: &Output, command: &str, ok: bool) -> serde_json::Value {
    assert!(
        output.stderr.is_empty(),
        "JSON mode emitted stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let keys = report
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from(["command", "data", "error", "ok", "schema", "schema_version"])
    );
    assert_eq!(report["schema"], "ripht.cli");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["command"], command);
    assert_eq!(report["ok"], ok);
    if ok {
        assert!(!report["data"].is_null());
        assert!(report["error"].is_null());
    } else {
        assert!(!report["error"].is_null());
        assert!(report["error"]["code"].is_string());
        assert!(report["error"]["message"].is_string());
    }
    report
}

pub fn metadata(
    build_lock_sha256: &str,
    link_plan_digest: &str,
    worker_digest: &str,
    php_digest: &str,
    provider: &ProviderPin,
    extensions: BuiltExtensions,
) -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        build_lock_sha256,
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTargetTriple::new(compatible_runtime_target_triple()).unwrap(),
        extensions,
        RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        RuntimeArtifactDigests::new(worker_digest, php_digest).unwrap(),
        RuntimeProvenance::new(provider.provider())
            .unwrap()
            .with_provider_version(provider.version())
            .unwrap()
            .with_link_plan_digest(link_plan_digest)
            .unwrap(),
    )
    .unwrap()
}

pub fn compatible_runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        _ => panic!("unsupported test target"),
    }
}

pub fn provider_execution_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
    }
}

pub fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

pub fn link_directives() -> Vec<String> {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];

    match std::env::consts::OS {
        "macos" => directives.extend([
            "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
            "rustc-link-lib=dylib=c++".to_string(),
            "rustc-link-lib=framework=CoreFoundation".to_string(),
            "rustc-link-lib=framework=CoreServices".to_string(),
            "rustc-link-lib=framework=SystemConfiguration".to_string(),
        ]),
        "linux" => directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
            "rustc-link-arg=-lstdc++".to_string(),
            "rustc-link-lib=dylib=c".to_string(),
            "rustc-link-lib=dylib=resolv".to_string(),
        ]),
        _ => directives.push("rustc-link-arg={prefix}/lib/libphp.a".to_string()),
    }

    directives
}

pub fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

pub fn static_php_archive() -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();

    for name in ["zend_jit.o/", "swoole_stdext.o/"] {
        let body = b"fixture";
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            "100644",
            body.len()
        );
        assert_eq!(header.len(), 60);
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(body);

        if !body.len().is_multiple_of(2) {
            archive.push(b'\n');
        }
    }

    archive
}

pub fn write_bundle(root: &Path) {
    write_bundle_with_worker_markers(root, None, None, None);
}

pub fn write_bundle_with_worker_marker(root: &Path, worker_marker: Option<&Path>) {
    write_bundle_with_worker_markers(root, worker_marker, None, None);
}

pub fn write_bundle_with_trace_markers(root: &Path, observer_marker: &Path, config_marker: &Path) {
    write_bundle_with_worker_markers(root, None, Some(observer_marker), Some(config_marker));
}

pub fn write_bundle_with_worker_markers(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
) {
    write_bundle_with_extensions(root, worker_marker, trace_marker, trace_config_marker, &[]);
}

/// Writes a bundle whose recipe requests `baseline` and whose build lock and
/// profile record each requested extension as bundled with PHP 8.5.0.
pub fn write_bundle_with_baseline(root: &Path, baseline: &[&str]) {
    write_bundle_with_extensions(root, None, None, None, baseline);
}

pub fn write_bundle_with_extensions(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
    baseline: &[&str],
) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // Header list comes from the contract, never restated — a local copy here
    // is what broke when the contract gained `Zend/zend_observer.h`.
    for header in REQUIRED_PHP_HEADERS {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .unwrap();
    let archive = static_php_archive();
    fs::write(root.join("prefix/lib/libphp.a"), &archive).unwrap();
    let archive_digest = format!("{:x}", Sha256::digest(&archive));
    let runtime_target = RuntimeTargetTriple::new(compatible_runtime_target_triple()).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.0",
        runtime_target.clone(),
        ExtensionInputs {
            baseline: baseline.iter().map(|name| name.to_string()).collect(),
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .build()
    .unwrap();
    let provider = ProviderPin::new(
        "test-provider",
        "1.0.0",
        RuntimeTargetTriple::new(provider_execution_target_triple()).unwrap(),
        "1".repeat(64),
    )
    .unwrap();
    let closure = BuiltExtensions::new(recipe.extensions().iter().map(|extension| {
        BuiltExtension::builtin(
            extension.name().clone(),
            extension.sources().iter().copied(),
            Some("8.5.0".to_string()),
        )
        .unwrap()
    }))
    .unwrap();
    let build_lock = RuntimeBuildLock::new_with_resolved_extensions(
        &recipe,
        provider.clone(),
        closure.clone(),
        vec![
            ResolvedArtifact::new(
                "php",
                ResolvedArtifactKind::Source,
                "https://example.com/php.tar.gz",
                "2".repeat(64),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let build_lock_sha256 = build_lock.sha256().unwrap();
    let directives = link_directives();
    let link_plan_path = root.join("prefix/lib/ripht-link-plan.json");
    fs::write(
        &link_plan_path,
        serde_json::json!({
            "schema_version": 5,
            "target": {
                "os": runtime_target.os().unwrap(),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": "lib/libphp.a",
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": "8.5.0",
                "php_tarball": "php-8.5.0.tar.xz",
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": &build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256(),
                "swoole_coroutine_context": "boost asm"
            }
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!("{:x}", Sha256::digest(fs::read(link_plan_path).unwrap()));
    let smoke_binary = env!("CARGO_BIN_EXE_ripht-cli-test-worker").replace('\'', "'\\''");
    let marker_line = worker_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("echo worker-started >> '{marker}'\n")
    });
    let trace_line = trace_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("printf '%s\\n' \"${{RIPHT_WORKER_FUNCTION_TRACING-unset}}\" >> '{marker}'\n")
    });
    let trace_config = trace_config_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("RIPHT_TEST_TRACE_CONFIG_MARKER='{marker}' ")
    });
    fs::write(
        root.join("worker"),
        format!(
            "#!/bin/sh\n{marker_line}{trace_line}{trace_config}RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION=8.5.0 exec '{smoke_binary}' --worker normal\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("php"),
        br#"#!/bin/sh
printf '%s\n' "$@" > "$RIPHT_TEST_PHP_ARGS"
cat "$RIPHT_TEST_COMPOSER_OUTPUT"
exit "${RIPHT_TEST_PHP_EXIT:-0}"
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [root.join("worker"), root.join("php")] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
    let worker_digest = format!(
        "{:x}",
        Sha256::digest(fs::read(root.join("worker")).unwrap())
    );
    let php_digest = format!("{:x}", Sha256::digest(fs::read(root.join("php")).unwrap()));
    let runtime = metadata(
        &build_lock_sha256,
        &link_plan_digest,
        &worker_digest,
        &php_digest,
        &provider,
        closure,
    );
    let notice = b"PHP fixture license\n";
    let notice_name = "php_LICENSE.txt";
    let licenses = RuntimeLicenseManifest::new(
        &runtime,
        provider,
        vec![
            RuntimeLicenseEntry::new(
                "php",
                "PHP-3.01",
                notice_name,
                format!("{:x}", Sha256::digest(notice)),
            )
            .unwrap(),
        ],
    )
    .unwrap();

    fs::write(root.join("ripht-recipe.json"), recipe.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-build-lock.json"),
        build_lock.to_json().unwrap(),
    )
    .unwrap();
    fs::write(root.join("ripht-runtime.json"), runtime.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-licenses.json"),
        licenses.to_json().unwrap(),
    )
    .unwrap();
    fs::create_dir(root.join("notices")).unwrap();
    fs::write(root.join("notices").join(notice_name), notice).unwrap();
}
