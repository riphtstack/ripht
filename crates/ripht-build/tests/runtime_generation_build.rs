//! Generations assembled from a staged prefix artifact and installed in a store.
//!
//! The artifact is staged from a fixture directory in the shape Static PHP CLI
//! writes. Nothing here runs SPC, Docker, or the network.

#![cfg(all(unix, any(target_os = "linux", target_os = "macos")))]

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, BuildState, BuildStore, BuildTree, BuildVerification, CurrentBuild,
    PackageSourcePolicy, RuntimeActivationMode, RuntimeAssemblyError, RuntimeBuildLock,
    RuntimePublicationDisposition, RuntimePublicationOutcome, RuntimeRecipe, RuntimeVerification,
    StaticPhpCliPlatformInputs, StaticPhpCliPrefixError, materialize_static_php_cli_prefix,
    read_static_php_cli_output, source_build_lock,
};
use ripht_runtime_manifest::{
    ExtensionInputs, ProviderPin, REQUIRED_PHP_HEADERS, RuntimeProfileMetadata, RuntimeTargetTriple,
};
use serde_json::json;
use sha2::{Digest, Sha256};

mod support;

use support::TestDirectory;

const PHP_VERSION: &str = "8.5.14";
const PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";
const CORE_EXTENSIONS: [&str; 12] = [
    "Core",
    "date",
    "hash",
    "json",
    "lexbor",
    "pcre",
    "random",
    "Reflection",
    "SPL",
    "standard",
    "uri",
    "Zend OPcache",
];

type Validator = fn(&Path) -> io::Result<()>;
type Store = BuildStore<Validator>;

#[test]
fn an_artifact_is_installed_under_its_content_and_left_unselected() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let outcome = fixture.install(&store);

    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(outcome.previous, None);

    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert_eq!(listing.current, CurrentBuild::Absent);

    let [entry] = listing.builds.as_slice() else {
        panic!("expected exactly one generation: {:?}", listing.builds);
    };

    assert_eq!(entry.id, outcome.build_id);
    assert_eq!(entry.state, BuildState::Ready);
    assert_eq!(entry.verification, Some(BuildVerification::Verified));
    assert!(!entry.selected);
    assert_eq!(fixture.scratch_entries(), Vec::<String>::new());

    for name in [
        "prefix/lib/libphp.a",
        "prefix/lib/ripht-link-plan.json",
        "php",
        "worker",
        "notices/php-src_LICENSE.txt",
        "ripht-recipe.json",
        "ripht-build-lock.json",
        "ripht-runtime.json",
        "ripht-licenses.json",
    ] {
        assert!(entry.path.join(name).is_file(), "{name} is missing");
    }

    assert_eq!(
        fs::read(entry.path.join("worker")).unwrap(),
        fs::read(fixture.worker()).unwrap()
    );
    assert!(fixture.artifact().join("php/bin/php").is_file());
}

#[test]
fn the_profile_records_the_worker_the_lock_and_the_typed_extension_records() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let root = store.generation_path(&fixture.install(&store).build_id);
    let profile = RuntimeProfileMetadata::from_json(
        &fs::read_to_string(root.join("ripht-runtime.json")).unwrap(),
    )
    .unwrap();
    let lock = RuntimeBuildLock::from_json(
        &fs::read_to_string(root.join("ripht-build-lock.json")).unwrap(),
    )
    .unwrap();

    assert_eq!(
        profile.runtime_fingerprint(),
        format!("sha256:{}", lock.sha256().unwrap())
    );
    assert_eq!(profile.build_lock_sha256(), lock.sha256().unwrap());
    assert_eq!(profile.php_version(), PHP_VERSION);
    assert_eq!(profile.artifacts().prefix().as_str(), "prefix");
    assert_eq!(profile.artifacts().worker().as_str(), "worker");
    assert_eq!(profile.artifacts().php().as_str(), "php");
    assert_eq!(
        profile.artifact_digests().worker(),
        sha256(&fs::read(fixture.worker()).unwrap())
    );
    assert_eq!(profile.extensions(), lock.resolved_extensions());
    assert!(
        profile
            .extensions()
            .iter()
            .any(|extension| extension.name().as_str() == "igbinary")
    );
    assert_eq!(
        profile.provenance().provider_version(),
        Some(lock.provider().version())
    );
    assert!(profile.provenance().link_plan_digest().is_some());
    assert!(profile.provenance().source_digest().is_some());
}

#[test]
fn installing_one_artifact_twice_reuses_its_generation() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let first = fixture.install(&store);
    let second = fixture.install(&store);

    assert_eq!(second.build_id, first.build_id);
    assert_eq!(second.disposition, RuntimePublicationDisposition::Reused);
    assert_eq!(fixture.scratch_entries(), Vec::<String>::new());
}

#[test]
fn a_different_worker_is_a_different_generation() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let first = fixture.install(&store);
    let mut worker = fs::read(fixture.worker()).unwrap();

    worker.extend_from_slice(b"# rebuilt\n");
    fixture.set_worker(&worker);

    let second = fixture.install(&store);

    assert_ne!(first.build_id, second.build_id);
    assert_eq!(second.disposition, RuntimePublicationDisposition::Published);
}

#[test]
fn an_assembled_tree_is_complete_and_disappears_with_its_owner() {
    let fixture = Fixture::new();

    let tree = fixture.assemble().unwrap();
    let path = tree.path().to_path_buf();

    validate_generation(&path).unwrap();
    assert_eq!(
        tree.build_lock_sha256(),
        RuntimeBuildLock::from_json(
            &fs::read_to_string(path.join("ripht-build-lock.json")).unwrap()
        )
        .unwrap()
        .sha256()
        .unwrap()
    );
    assert_eq!(fixture.scratch_entries().len(), 1);

    drop(tree);

    assert!(!path.exists());
    assert_eq!(fixture.scratch_entries(), Vec::<String>::new());
}

#[test]
fn an_artifact_with_a_changed_tree_is_refused() {
    let fixture = Fixture::new();

    fs::write(fixture.artifact().join("php/changed"), b"not staged").unwrap();

    fixture.assert_refused(|error| {
        matches!(
            error,
            RuntimeAssemblyError::Prefix(StaticPhpCliPrefixError::IdentityMismatch { .. })
        )
    });
}

#[test]
fn a_license_export_without_its_summary_is_refused() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.artifact().join("provider-licenses/SUMMARY.json")).unwrap();

    fixture.assert_refused(|error| matches!(error, RuntimeAssemblyError::Licenses(_)));
}

#[test]
fn a_staged_worker_mismatch_preserves_the_selected_generation() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let selected = store
        .install(
            fixture.assemble().unwrap().path(),
            Some(RuntimeActivationMode::Initialize),
        )
        .unwrap()
        .build_id;

    for (version, modules, zend_modules, message) in [
        (PHP_VERSION, &["ripht"][..], &[][..], "igbinary"),
        ("8.5.99", &["igbinary", "ripht"][..], &[][..], "8.5.99"),
        (
            PHP_VERSION,
            &["igbinary", "ripht"][..],
            &["Trace Module"][..],
            "trace module",
        ),
    ] {
        fixture.set_worker(ripht_worker_script(version, modules, zend_modules).as_bytes());

        let error = fixture.assemble().unwrap_err();

        assert_eq!(error.code(), "worker_invalid");
        assert!(error.to_string().contains(message), "{error}");
        let listing = store.list(RuntimeVerification::Structural).unwrap();
        assert_eq!(listing.current, CurrentBuild::Selected(selected.clone()));
        assert_eq!(listing.builds.len(), 1);
        assert!(fixture.scratch_entries().is_empty());
    }
}

#[test]
fn a_missing_worker_is_refused() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.worker()).unwrap();

    fixture.assert_refused(|error| matches!(error, RuntimeAssemblyError::WorkerMissing { .. }));
}

#[test]
fn a_worker_without_execute_permission_is_refused() {
    let fixture = Fixture::new();

    fs::set_permissions(fixture.worker(), fs::Permissions::from_mode(0o644)).unwrap();

    fixture
        .assert_refused(|error| matches!(error, RuntimeAssemblyError::WorkerNotExecutable { .. }));
}

#[test]
fn a_worker_that_is_a_directory_is_refused() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.worker()).unwrap();
    fs::create_dir(fixture.worker()).unwrap();

    fixture.assert_refused(|error| matches!(error, RuntimeAssemblyError::WorkerNotRegular { .. }));
}

#[test]
fn an_empty_worker_is_refused() {
    let fixture = Fixture::new();

    fixture.set_worker(b"");

    fixture.assert_refused(|error| matches!(error, RuntimeAssemblyError::WorkerEmpty { .. }));
}

/// A staged prefix artifact, moved after staging, beside a worker that matches it.
struct Fixture {
    root: TestDirectory,
}

impl Fixture {
    fn new() -> Self {
        let root = TestDirectory::new("runtime-build");
        let workspace = root.join("workspace");

        for directory in [
            workspace.join("buildroot/bin"),
            workspace.join("buildroot/include/php/main"),
            workspace.join("buildroot/include/php/Zend"),
            workspace.join("buildroot/lib"),
            workspace.join("downloads"),
            workspace.join("source/php-src/main"),
            root.join("scratch"),
            root.join("staged"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }

        write_provider_output(&workspace);
        write_buildroot(&workspace);
        stage_artifact(root.path(), &workspace, &root.join("staged"));
        fs::rename(root.join("staged"), root.join("artifact")).unwrap();

        let fixture = Self { root };

        fixture.set_worker(
            ripht_worker_script(PHP_VERSION, &["igbinary", "ripht"], &["Zend OPcache"]).as_bytes(),
        );
        fixture
    }

    fn artifact(&self) -> PathBuf {
        self.root.join("artifact")
    }

    fn worker(&self) -> PathBuf {
        self.root.join("worker")
    }

    fn set_worker(&self, bytes: &[u8]) {
        write_executable(&self.worker(), bytes);
    }

    fn store(&self) -> Store {
        let validator: Validator = validate_generation;

        BuildStore::open(self.root.join("runtime-store"), validator).unwrap()
    }

    fn assemble(&self) -> Result<BuildTree, RuntimeAssemblyError> {
        BuildTree::from_prefix_artifact(
            &self.artifact(),
            &self.worker(),
            &self.root.join("scratch"),
        )
    }

    fn install(&self, store: &Store) -> RuntimePublicationOutcome {
        store
            .install(self.assemble().unwrap().path(), None)
            .unwrap()
    }

    fn scratch_entries(&self) -> Vec<String> {
        fs::read_dir(self.root.join("scratch"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Asserts that assembly fails as `expected` says and leaves nothing behind.
    fn assert_refused(&self, expected: impl FnOnce(&RuntimeAssemblyError) -> bool) {
        let error = self.assemble().unwrap_err();

        assert!(expected(&error), "unexpected refusal: {error:?}");
        assert_eq!(self.scratch_entries(), Vec::<String>::new());
    }
}

/// Stages `workspace` into `artifact` the way `ripht-prefix stage` lays it out.
fn stage_artifact(root: &Path, workspace: &Path, artifact: &Path) {
    let extensions = ExtensionInputs {
        baseline: vec!["igbinary".to_string()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .unwrap();
    let target = RuntimeTargetTriple::new(runtime_target()).unwrap();
    let recipe = RuntimeRecipe::builder(PHP_VERSION, target.clone(), extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();
    let provider =
        ProviderPin::new("static-php-cli", PROVIDER_VERSION, target, "e".repeat(64)).unwrap();
    let output = read_static_php_cli_output(&recipe, workspace).unwrap();
    let lock = source_build_lock(&recipe, output, provider).unwrap();
    let prefix = materialize_static_php_cli_prefix(
        &recipe,
        &lock,
        workspace,
        &artifact.join("php"),
        &platform_inputs(root),
    )
    .unwrap();

    fs::write(
        artifact.join("ripht-recipe.json"),
        recipe.to_json().unwrap(),
    )
    .unwrap();
    fs::write(
        artifact.join("stage.json"),
        serde_json::to_vec(&json!({
            "prefix": prefix.path(),
            "identity": prefix.identity(),
            "build_lock": lock,
        }))
        .unwrap(),
    )
    .unwrap();
    write_license_export(&artifact.join("provider-licenses"));
}

/// The structural check a consumer would supply: the profile, lock, and both
/// executables agree.
fn validate_generation(path: &Path) -> io::Result<()> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let text = |name: &str| fs::read_to_string(path.join(name));
    let profile = RuntimeProfileMetadata::from_json(&text("ripht-runtime.json")?)
        .map_err(|error| invalid(error.to_string()))?;
    let recipe = RuntimeRecipe::from_json(&text("ripht-recipe.json")?)
        .map_err(|error| invalid(error.to_string()))?;
    let lock = RuntimeBuildLock::from_json(&text("ripht-build-lock.json")?)
        .map_err(|error| invalid(error.to_string()))?;

    lock.validate_runtime_profile(&recipe, &profile)
        .map_err(|error| invalid(error.to_string()))?;
    text("ripht-licenses.json")?;

    for (name, expected) in [
        ("worker", profile.artifact_digests().worker()),
        ("php", profile.artifact_digests().php()),
    ] {
        let mode = fs::metadata(path.join(name))?.permissions().mode();

        if mode & 0o111 == 0 || sha256(&fs::read(path.join(name))?) != expected {
            return Err(invalid(format!("{name} is not the recorded executable")));
        }
    }

    fs::metadata(path.join("prefix/lib/libphp.a"))?;
    fs::metadata(path.join("notices"))?;

    Ok(())
}

/// A `ripht` worker that reports its linked PHP when probed through `run`.
fn ripht_worker_script(version: &str, extensions: &[&str], zend_extensions: &[&str]) -> String {
    let mut profile: serde_json::Value = serde_json::from_str(&probe_json(extensions)).unwrap();
    profile["php_version"] = json!(version);
    profile["zend_extensions"] = json!(zend_extensions);

    format!(
        r#"#!/bin/sh
[ "$1" = run ] && [ "$2" = -n ] && [ "$3" = -r ] || exit 2
printf '%s' '{profile}'
"#
    )
}

fn probe_json(extensions: &[&str]) -> String {
    json!({
        "php_version": PHP_VERSION,
        "sapi": "cli",
        "zts": false,
        "extensions": extensions
            .iter()
            .chain(CORE_EXTENSIONS.iter())
            .collect::<Vec<_>>(),
    })
    .to_string()
}

fn write_provider_output(workspace: &Path) {
    fs::write(workspace.join("downloads/php.tar.xz"), b"php source").unwrap();
    fs::write(
        workspace.join("downloads/.cache.json"),
        serde_json::to_vec_pretty(&json!({
            "php-src": {
                "source": {
                    "cache_type": "archive",
                    "filename": "php.tar.xz",
                    "version": PHP_VERSION,
                    "config": {"domain": "https://www.php.net"},
                    "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\PhpRelease"
                },
                "binary": []
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        workspace.join("buildroot/build-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema-version": 1,
            "spc-version": "3.0.0-alpha1",
            "target": {
                "platform": provider_platform(),
                "libc": cfg!(target_os = "linux").then_some("musl"),
            },
            "packages": [
                {"name": "php", "type": "target", "artifact": "php-src"},
                {"name": "ext-igbinary", "type": "php-extension", "artifact": null}
            ],
            "targets": {
                "php": {
                    "version": PHP_VERSION,
                    "thread-safety": "nts",
                    "sapis": ["cli", "embed"],
                    "extensions": {
                        "all": ["igbinary"],
                        "static": ["igbinary"],
                        "shared": []
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_buildroot(workspace: &Path) {
    let buildroot = workspace.join("buildroot");
    let php = format!("#!/bin/sh\nprintf '%s' '{}'\n", probe_json(&["igbinary"]));

    write_executable(&buildroot.join("bin/php"), php.as_bytes());

    let libs = format!("-L{}/lib -lphp -lstdc++", buildroot.display());
    let php_config = format!(
        "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"{libs}\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
        buildroot.display(),
    );

    write_executable(&buildroot.join("bin/php-config"), php_config.as_bytes());
    fs::write(
        buildroot.join("include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .unwrap();
    fs::write(
        buildroot.join("include/php/main/php_version.h"),
        format!("#define PHP_VERSION \"{PHP_VERSION}\"\n"),
    )
    .unwrap();

    for header in REQUIRED_PHP_HEADERS {
        let path = buildroot.join("include/php").join(header);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture header\n").unwrap();
    }

    write_archive(&buildroot.join("lib/libphp.a"), &["zend_jit.o"]);
    fs::write(workspace.join("source/php-src/main/main.c"), b"patched\n").unwrap();
}

fn write_license_export(directory: &Path) {
    fs::create_dir(directory).unwrap();
    fs::write(
        directory.join("SUMMARY.json"),
        serde_json::to_vec_pretty(&json!({
            "artifacts": {"php-src": {"license": "PHP-3.01", "dumped-at": null}},
            "summary": {}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        directory.join("php-src_LICENSE.txt"),
        b"PHP License 3.01 fixture\n",
    )
    .unwrap();
}

fn platform_inputs(root: &Path) -> StaticPhpCliPlatformInputs {
    if cfg!(target_os = "macos") {
        let compiler_rt = root.join("libclang_rt.osx.a");

        write_archive(&compiler_rt, &["builtins.o"]);

        StaticPhpCliPlatformInputs::MacOs {
            compiler_sha256: "a".repeat(64),
            sdk_sha256: "b".repeat(64),
            compiler_rt_sha256: sha256(&fs::read(&compiler_rt).unwrap()),
            compiler_rt,
        }
    } else {
        StaticPhpCliPlatformInputs::Linux {
            compiler_sha256: "a".repeat(64),
        }
    }
}

fn write_executable(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_archive(path: &Path, members: &[&str]) {
    let mut archive = fs::File::create(path).unwrap();

    archive.write_all(b"!<arch>\n").unwrap();

    for member in members {
        let body = b"fixture";
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            format!("{member}/"),
            "0",
            "0",
            "0",
            "100644",
            body.len(),
        );

        assert_eq!(header.len(), 60);
        archive.write_all(header.as_bytes()).unwrap();
        archive.write_all(body).unwrap();

        if !body.len().is_multiple_of(2) {
            archive.write_all(b"\n").unwrap();
        }
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn runtime_target() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        _ => panic!("unsupported test target"),
    }
}

fn provider_platform() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "macos-aarch64",
        ("x86_64", "macos") => "macos-x86_64",
        ("aarch64", "linux") => "linux-aarch64",
        ("x86_64", "linux") => "linux-x86_64",
        _ => panic!("unsupported test target"),
    }
}
