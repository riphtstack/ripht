//! The runtime generation fixture shared by the `ripht-host` runtime-bundle tests.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::fmt::{Debug, Display};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;

use ripht_build::{
    BuildActivationMode, BuildId, BuildSapi, BuildStore, PackageSourcePolicy, ResolvedArtifact,
    ResolvedArtifactKind, RuntimeBuildLock, RuntimeRecipe,
};
use ripht_runtime_manifest::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, LINK_PLAN_SCHEMA_VERSION, ProviderPin,
    RuntimeArtifactDigests, RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest,
    RuntimeProfile, RuntimeProfileInput, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple,
    ThreadModel, php_static_library,
};
use sha2::{Digest, Sha256};

/// The generation's worker executable.
#[cfg(unix)]
pub const WORKER: &str = "worker";
/// The generation's PHP executable.
#[cfg(unix)]
pub const PHP: &str = "php";
/// The generation's worker executable.
#[cfg(windows)]
pub const WORKER: &str = "worker.exe";
/// A Windows generation's PHP binary is its worker.
#[cfg(windows)]
pub const PHP: &str = WORKER;

/// The fixture's worker and PHP executables.
const EXECUTABLE: &[u8] = b"#!/bin/sh\nexit 0\n";

/// The static PHP library of a generation at `root`.
pub fn static_library(root: &Path) -> PathBuf {
    root.join("prefix")
        .join(php_static_library(std::env::consts::OS))
}

/// A temporary directory removed on drop, even after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` cannot delete it and hides
/// that failure. Drop restores owner access to the tree, removes it, and panics
/// with the path when that fails, or reports it on stderr when the thread is
/// already panicking.
pub struct TempDirectory(PathBuf);

impl TempDirectory {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let Err(error) = make_tree_writable(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
        else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if thread::panicking() {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

pub fn tempdir() -> io::Result<TempDirectory> {
    tempfile::tempdir().map(|directory| TempDirectory(directory.keep()))
}

/// Gives the owner write access to every directory: a Unix generation freezes
/// its directories.
#[cfg(unix)]
fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if !metadata.is_dir() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    for entry in fs::read_dir(path)? {
        make_tree_writable(&entry?.path())?;
    }

    Ok(())
}

/// Clears the read-only attribute from every file: a Windows generation freezes
/// its files.
#[cfg(windows)]
fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    } else if metadata.is_file() {
        let mut permissions = metadata.permissions();

        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the test removes the frozen tree it published"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }

    Ok(())
}

/// Builds a generation with `write` in a scratch directory and installs it into
/// the store at `store` through a real [`BuildStore`], so the result is a
/// content-addressed, frozen generation.
pub fn install_generation<E: Debug + Display>(
    store: &Path,
    validator: impl Fn(&Path) -> Result<(), E>,
    activation: Option<BuildActivationMode>,
    write: impl FnOnce(&Path),
) -> BuildId {
    let source = tempfile::tempdir().unwrap();

    write(source.path());
    fs::create_dir_all(store).unwrap();

    let store = BuildStore::open(store, validator).unwrap();
    #[cfg(unix)]
    let outcome = match activation {
        Some(mode) => store.install_and_activate(source.path(), mode),
        None => store.install(source.path()),
    };
    #[cfg(not(unix))]
    let outcome = {
        assert!(activation.is_none(), "activation is Unix-only");
        store.install(source.path())
    };
    outcome.unwrap().build_id
}

/// A generation whose tree digest depends on `variant`.
pub fn write_variant_bundle(root: &Path, variant: &str) {
    write_bundle(root);
    fs::write(root.join("variant"), variant).unwrap();
}

fn metadata(
    target: RuntimeTargetTriple,
    build_lock_sha256: &str,
    link_plan_digest: &str,
    provider: &ProviderPin,
    extensions: BuiltExtensions,
    worker_sha256: &str,
) -> RuntimeProfile {
    RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: build_lock_sha256.into(),
        php_version: "8.5.14".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: target,
        extensions: extensions,
        artifacts: RuntimeArtifacts::new("prefix", WORKER, PHP).unwrap(),
        artifact_digests: RuntimeArtifactDigests::new(worker_sha256, php_sha256(worker_sha256))
            .unwrap(),
        provenance: RuntimeProvenance::new(provider.provider())
            .unwrap()
            .with_provider_version(provider.version())
            .unwrap()
            .with_link_plan_digest(link_plan_digest)
            .unwrap(),
    })
    .unwrap()
}

#[cfg(unix)]
fn php_sha256(_worker_sha256: &str) -> String {
    sha256(EXECUTABLE)
}

#[cfg(windows)]
fn php_sha256(worker_sha256: &str) -> String {
    worker_sha256.to_string()
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn compatible_runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test target"),
    }
}

pub fn provider_execution_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("x86_64", "windows", _) => "x86_64-pc-windows-msvc",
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
        "windows" => {
            directives.push("rustc-link-arg={prefix}/lib/php8embed.lib".to_string());
            directives.extend(
                ripht_runtime_manifest::WINDOWS_REQUIRED_LINK_DIRECTIVES.map(str::to_string),
            );
        }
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

    let body = b"fixture";
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "zend_jit.o/",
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

    archive
}

pub fn write_bundle(root: &Path) {
    write_bundle_with_worker(root, EXECUTABLE);
}

/// A generation whose worker executable holds `worker`.
pub fn write_bundle_with_worker(root: &Path, worker: &[u8]) {
    write_generation(root, compatible_runtime_target_triple(), worker);
}

pub fn write_bundle_for_target(root: &Path, target: &str) {
    write_generation(root, target, EXECUTABLE);
}

/// The headers a generation's prefix carries on this host.
fn prefix_headers() -> Vec<&'static str> {
    let mut headers = ripht_runtime_manifest::REQUIRED_PHP_HEADERS.to_vec();

    if cfg!(windows) {
        headers.extend(ripht_runtime_manifest::WINDOWS_REQUIRED_PHP_HEADERS);
    }

    headers
}

fn write_generation(root: &Path, target: &str, worker: &[u8]) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // From the contract, not restated. See the `ripht-cli` package fixture for
    // the same note.
    for header in prefix_headers() {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(
        root.join("prefix/include/php/main/php_version.h"),
        b"#define PHP_VERSION \"8.5.14\"\n#define PHP_VERSION_ID 80514\n",
    )
    .unwrap();
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .unwrap();
    let archive = static_php_archive();
    fs::write(static_library(root), &archive).unwrap();
    let archive_digest = sha256(&archive);
    let extensions = ExtensionInputs::new().resolve().unwrap();
    let runtime_target = RuntimeTargetTriple::new(target).unwrap();
    let recipe = RuntimeRecipe::builder("8.5.14", runtime_target.clone(), extensions)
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
            Some("8.5.14".to_string()),
        )
        .unwrap()
    }))
    .unwrap();
    let build_lock = RuntimeBuildLock::new(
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
            "schema_version": LINK_PLAN_SCHEMA_VERSION,
            "target": {
                "os": runtime_target.os().unwrap(),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": php_static_library(std::env::consts::OS),
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": "8.5.14",
                "php_tarball": "php-8.5.14.tar.xz",
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": &build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256()
            }
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = sha256(&fs::read(link_plan_path).unwrap());
    let runtime = metadata(
        runtime_target,
        &build_lock_sha256,
        &link_plan_digest,
        &provider,
        closure,
        &sha256(worker),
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

    fs::write(root.join(WORKER), worker).unwrap();
    #[cfg(unix)]
    {
        fs::write(root.join(PHP), EXECUTABLE).unwrap();
        for path in [root.join(WORKER), root.join(PHP)] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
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
