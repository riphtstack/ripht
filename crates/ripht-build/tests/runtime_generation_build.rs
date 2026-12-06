//! `RuntimeStore::build` against a fake provider run.
//!
//! The provider output is a fixture directory in the shape Static PHP CLI
//! writes, and the "provider" is a shell script whose digest is pinned. Nothing
//! here runs SPC, Docker, or the network.

#![cfg(all(unix, any(target_os = "linux", target_os = "macos")))]

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use ripht_build::{
    BuildSapi, PackageSourcePolicy, RuntimeActivationMode, RuntimeAssemblyError, RuntimeBuildError,
    RuntimeBuildLock, RuntimeCurrentPointer, RuntimeGcOptions, RuntimeGenerationBuild,
    RuntimeGenerationSelector, RuntimeGenerationState, RuntimeGenerationTree,
    RuntimeGenerationVerification, RuntimePublicationDisposition, RuntimeRecipe,
    RuntimeSelectDisposition, RuntimeStore, RuntimeVerification, StaticPhpCliOutputReadError,
    StaticPhpCliPlatformInputs, StaticPhpCliPrefixError, StaticPhpCliProbeExecution,
    StaticPhpCliProvider, materialize_static_php_cli_prefix, read_static_php_cli_output,
};
use ripht_runtime_manifest::{
    ExtensionInputs, ProviderPin, REQUIRED_PHP_HEADERS, RuntimeProfileMetadata, RuntimeTargetTriple,
};
use serde_json::json;
use sha2::{Digest, Sha256};

mod support;

use support::TestDirectory;

const PHP_VERSION: &str = "8.5.13";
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
type Store = RuntimeStore<Validator>;
type BuildError = RuntimeBuildError<io::Error>;

#[test]
fn a_relocated_prefix_artifact_builds_the_same_unselected_generation() {
    let fixture = Fixture::new();
    fixture.set_worker(
        ripht_worker_script(PHP_VERSION, &["swoole", "ripht"], &["Zend OPcache"]).as_bytes(),
    );
    let store = fixture.store();
    let existing = fixture.build_into(&store, None).unwrap();
    let artifact = fixture.prefix_artifact();
    let tree = RuntimeGenerationTree::from_prefix_artifact(
        &artifact,
        &fixture.worker(),
        &fixture.scratch(),
    )
    .unwrap();
    let staged = store.install(tree.path(), None).unwrap();

    assert_eq!(staged.generation, existing.generation);
    assert_eq!(staged.disposition, RuntimePublicationDisposition::Reused);
    assert!(!fixture.store_root().join("current").exists());
    assert!(artifact.join("php/bin/php").is_file());
}

#[test]
fn a_prefix_artifact_with_a_changed_tree_is_refused() {
    let fixture = Fixture::new();
    let artifact = fixture.prefix_artifact();
    fs::write(artifact.join("php/changed"), b"not staged").unwrap();
    let result = RuntimeGenerationTree::from_prefix_artifact(
        &artifact,
        &fixture.worker(),
        &fixture.scratch(),
    );

    assert!(matches!(
        result,
        Err(RuntimeAssemblyError::Prefix(
            StaticPhpCliPrefixError::IdentityMismatch { .. }
        ))
    ));
    fixture.assert_untouched();
}

#[test]
fn a_staged_worker_mismatch_preserves_the_selected_generation() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let selected = fixture
        .build_into(&store, Some(RuntimeActivationMode::Initialize))
        .unwrap()
        .generation;
    let artifact = fixture.prefix_artifact();

    for (version, modules, zend_modules, message) in [
        (PHP_VERSION, &["ripht"][..], &[][..], "swoole"),
        ("8.5.99", &["swoole", "ripht"][..], &[][..], "8.5.99"),
        (
            PHP_VERSION,
            &["swoole", "ripht"][..],
            &["Trace Module"][..],
            "trace module",
        ),
    ] {
        fixture.set_worker(ripht_worker_script(version, modules, zend_modules).as_bytes());

        let error = RuntimeGenerationTree::from_prefix_artifact(
            &artifact,
            &fixture.worker(),
            &fixture.scratch(),
        )
        .unwrap_err();

        assert_eq!(error.code(), "worker_invalid");
        assert!(error.to_string().contains(message), "{error}");
        let listing = store.list(RuntimeVerification::Structural).unwrap();
        assert_eq!(
            listing.current,
            RuntimeCurrentPointer::Selected(selected.clone())
        );
        assert_eq!(listing.generations.len(), 1);
        assert!(fixture.scratch_entries().is_empty());
    }
}

/// A pinned fake provider, its finished output, and everything else a build needs.
struct Fixture {
    root: TestDirectory,
    recipe: RuntimeRecipe,
    provider: StaticPhpCliProvider,
    platform: StaticPhpCliPlatformInputs,
    probe: StaticPhpCliProbeExecution,
}

impl Fixture {
    fn new() -> Self {
        Self::with_extensions(&["swoole"], &["swoole"])
    }

    /// A fixture whose recipe requests `baseline` and whose staged `bin/php`
    /// reports `reported` beside the core set.
    fn with_extensions(baseline: &[&str], reported: &[&str]) -> Self {
        let php = php_script(reported);
        let root = TestDirectory::new("runtime-build");
        let workspace = root.path().join("workspace");

        for directory in [
            workspace.join("buildroot/bin"),
            workspace.join("buildroot/include/php/main"),
            workspace.join("buildroot/include/php/Zend"),
            workspace.join("buildroot/lib"),
            workspace.join("downloads"),
            workspace.join("source/php-src/main"),
            root.path().join("scratch"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }

        let extensions = ExtensionInputs {
            baseline: baseline.iter().map(|name| name.to_string()).collect(),
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap();
        let recipe = RuntimeRecipe::builder(
            PHP_VERSION,
            RuntimeTargetTriple::new(runtime_target()).unwrap(),
            extensions,
        )
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();

        write_provider_output(&workspace);
        write_buildroot(&workspace, &php);
        write_license_export(&root.path().join("license-export"));
        write_executable(&root.path().join("worker"), b"#!/bin/sh\nexit 0\n");

        let executable = root.path().join("spc");
        let executable_bytes = b"#!/bin/sh\nexit 0\n";

        write_executable(&executable, executable_bytes);

        let pin = ProviderPin::new(
            "static-php-cli",
            PROVIDER_VERSION,
            RuntimeTargetTriple::new(execution_target()).unwrap(),
            sha256(executable_bytes),
        )
        .unwrap();
        let provider = StaticPhpCliProvider::open(&executable, pin).unwrap();
        let platform = platform_inputs(root.path());

        Self {
            root,
            recipe,
            provider,
            platform,
            probe: StaticPhpCliProbeExecution::default(),
        }
    }

    fn prefix_artifact(&self) -> PathBuf {
        let artifact = self.root.path().join("artifact");
        fs::create_dir(&artifact).unwrap();
        let workspace = self.workspace();
        let output = read_static_php_cli_output(&self.recipe, &workspace).unwrap();
        let lock = self.provider.build_lock(&self.recipe, output).unwrap();
        let prefix = materialize_static_php_cli_prefix(
            &self.recipe,
            &lock,
            &workspace,
            &artifact.join("php"),
            &self.platform,
        )
        .unwrap();

        fs::write(
            artifact.join("ripht-recipe.json"),
            self.recipe.to_json().unwrap(),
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

        let relocated = self.root.path().join("relocated-artifact");
        fs::rename(&artifact, &relocated).unwrap();
        relocated
    }

    fn workspace(&self) -> PathBuf {
        self.root.path().join("workspace")
    }

    fn scratch(&self) -> PathBuf {
        self.root.path().join("scratch")
    }

    fn worker(&self) -> PathBuf {
        self.root.path().join("worker")
    }

    fn license_export(&self) -> PathBuf {
        self.root.path().join("license-export")
    }

    fn store_root(&self) -> PathBuf {
        self.root.path().join("runtime-store")
    }

    fn store(&self) -> Store {
        let validator: Validator = validate_generation;

        RuntimeStore::open(self.store_root(), validator).unwrap()
    }

    /// Runs `build` with paths this fixture owns.
    fn run<T>(&self, with: impl FnOnce(&RuntimeGenerationBuild<'_>) -> T) -> T {
        let workspace = self.workspace();
        let license_export = self.license_export();
        let worker = self.worker();
        let scratch = self.scratch();

        with(&RuntimeGenerationBuild {
            recipe: &self.recipe,
            provider: &self.provider,
            platform: &self.platform,
            provider_output: &workspace,
            license_export: &license_export,
            worker: &worker,
            scratch: &scratch,
            probe: self.probe,
        })
    }

    fn build_into(
        &self,
        store: &Store,
        activation: Option<RuntimeActivationMode>,
    ) -> Result<ripht_build::RuntimePublicationOutcome, BuildError> {
        self.run(|build| store.build(build, activation))
    }

    fn set_worker(&self, bytes: &[u8]) {
        write_executable(&self.worker(), bytes);
    }

    fn scratch_entries(&self) -> Vec<String> {
        fs::read_dir(self.scratch())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn rewrite(&self, relative: &str, from: &str, to: &str) {
        let path = self.workspace().join(relative);
        let text = fs::read_to_string(&path).unwrap();

        assert!(text.contains(from), "{relative} does not contain {from}");
        fs::write(path, text.replace(from, to)).unwrap();
    }

    /// Asserts that the last build published nothing and left nothing behind.
    fn assert_untouched(&self) {
        assert!(
            !self.store_root().exists(),
            "a failed build created the store"
        );
        assert_eq!(self.scratch_entries(), Vec::<String>::new());
    }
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

/// A `bin/php` that reports `extensions` (plus the core set) and exits.
fn php_script(extensions: &[&str]) -> String {
    format!("#!/bin/sh\nprintf '%s' '{}'\n", probe_json(extensions))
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

/// A `bin/php` that creates `started`, waits for `release`, then reports.
fn gated_php_script(started: &Path, release: &Path) -> String {
    format!(
        "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do /bin/sleep 0.05; done\nprintf '%s' '{}'\n",
        started.display(),
        release.display(),
        probe_json(&["swoole"]),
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
                {"name": "ext-swoole", "type": "php-extension", "artifact": null}
            ],
            "targets": {
                "php": {
                    "version": PHP_VERSION,
                    "thread-safety": "nts",
                    "sapis": ["cli", "embed"],
                    "extensions": {
                        "all": ["swoole"],
                        "static": ["swoole"],
                        "shared": []
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_buildroot(workspace: &Path, php: &str) {
    let buildroot = workspace.join("buildroot");

    write_executable(&buildroot.join("bin/php"), php.as_bytes());

    let libs = format!("-L{}/lib -lphp -lstdc++", buildroot.display());
    let php_config = format!(
        "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"{libs}\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
        buildroot.display(),
    );

    write_executable(&buildroot.join("bin/php-config"), php_config.as_bytes());
    fs::write(
        buildroot.join("include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n#define SW_USE_ASM_CONTEXT 1\n",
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

    write_archive(
        &buildroot.join("lib/libphp.a"),
        &["zend_jit.o", "swoole_stdext.o"],
    );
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

fn execution_target() -> &'static str {
    match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        cfg!(target_env = "musl"),
    ) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", true) => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", true) => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", false) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", false) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
    }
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

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);

    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `during` while a build of `fixture` is blocked inside its `bin/php`
/// probe, which is the middle of source preparation, then releases the build.
fn while_a_build_prepares<T>(
    fixture: &Fixture,
    store: &Store,
    during: impl FnOnce() -> T,
) -> (ripht_build::RuntimePublicationOutcome, T) {
    let started = fixture.root.path().join("probe-started");
    let release = fixture.root.path().join("probe-release");

    // The gated script replaces the fixture's fast one, so the buildroot is
    // rewritten before the build reads it.
    write_executable(
        &fixture.workspace().join("buildroot/bin/php"),
        gated_php_script(&started, &release).as_bytes(),
    );

    thread::scope(|scope| {
        let build = scope.spawn(|| fixture.build_into(store, None));

        wait_for(&started);

        let observed = during();

        fs::write(&release, b"").unwrap();

        (build.join().unwrap().unwrap(), observed)
    })
}

#[test]
fn a_build_publishes_a_generation_named_by_its_content_and_leaves_current_alone() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let outcome = fixture.build_into(&store, None).unwrap();

    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(outcome.previous, None);

    let listing = store.list(RuntimeVerification::Full).unwrap();

    assert_eq!(listing.current, RuntimeCurrentPointer::Absent);

    let [entry] = listing.generations.as_slice() else {
        panic!("expected exactly one generation: {:?}", listing.generations);
    };

    assert_eq!(entry.id, outcome.generation);
    assert_eq!(entry.state, RuntimeGenerationState::Ready);
    assert_eq!(
        entry.verification,
        Some(RuntimeGenerationVerification::Verified)
    );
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
}

#[test]
fn the_profile_records_the_worker_the_lock_and_the_typed_extension_records() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let outcome = fixture.build_into(&store, None).unwrap();
    let root = store
        .root()
        .join("generations")
        .join(outcome.generation.as_str());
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
            .any(|extension| extension.name().as_str() == "swoole")
    );
    assert_eq!(
        profile.provenance().provider_version(),
        Some(lock.provider().version())
    );
    assert!(profile.provenance().link_plan_digest().is_some());
    assert!(profile.provenance().source_digest().is_some());
}

#[test]
fn identical_builds_share_a_generation_id_and_the_second_reports_reuse() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let first = fixture.build_into(&store, None).unwrap();
    let second = fixture.build_into(&store, None).unwrap();

    assert_eq!(first.generation, second.generation);
    assert_eq!(first.disposition, RuntimePublicationDisposition::Published);
    assert_eq!(second.disposition, RuntimePublicationDisposition::Reused);
    assert_eq!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .generations
            .len(),
        1
    );
    assert_eq!(fixture.scratch_entries(), Vec::<String>::new());
}

#[test]
fn a_different_worker_is_a_different_generation() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let first = fixture.build_into(&store, None).unwrap();

    fixture.set_worker(b"#!/bin/sh\nexit 1\n");

    let second = fixture.build_into(&store, None).unwrap();

    assert_ne!(first.generation, second.generation);
    assert_eq!(second.disposition, RuntimePublicationDisposition::Published);
    assert_eq!(
        store
            .list(RuntimeVerification::Structural)
            .unwrap()
            .generations
            .len(),
        2
    );
}

#[test]
fn an_activating_build_selects_the_generation_it_publishes() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let outcome = fixture
        .build_into(&store, Some(RuntimeActivationMode::Initialize))
        .unwrap();
    let listing = store.list(RuntimeVerification::Structural).unwrap();

    assert_eq!(
        listing.current,
        RuntimeCurrentPointer::Selected(outcome.generation.clone())
    );
    assert!(listing.generations[0].selected);
}

#[test]
fn store_operations_succeed_while_a_build_prepares_its_source() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let first = fixture.build_into(&store, None).unwrap().generation;

    fixture.set_worker(b"#!/bin/sh\nexit 2\n");

    let second = fixture
        .build_into(&store, Some(RuntimeActivationMode::Initialize))
        .unwrap()
        .generation;

    fixture.set_worker(b"#!/bin/sh\nexit 3\n");

    let (third, observed) = while_a_build_prepares(&fixture, &store, || {
        let listing = store.list(RuntimeVerification::Structural).unwrap();
        let selected = store
            .select(&RuntimeGenerationSelector::from(&first))
            .unwrap();
        let collected = store.gc(RuntimeGcOptions::default()).unwrap();
        let entries = fs::read_dir(store.root().join("staging")).unwrap().count();

        (listing, selected, collected, entries)
    });
    let (listing, selected, collected, staging_entries) = observed;

    assert_eq!(listing.generations.len(), 2);
    assert_eq!(
        listing.current,
        RuntimeCurrentPointer::Selected(second.clone())
    );
    assert_eq!(selected.disposition, RuntimeSelectDisposition::Switched);
    assert_eq!(selected.generation, first);
    assert_eq!(collected.retired, vec![second]);
    assert_eq!(staging_entries, 0);
    assert_ne!(third.generation, first);
    assert_eq!(third.disposition, RuntimePublicationDisposition::Published);

    let listing = store.list(RuntimeVerification::Full).unwrap();
    let ids = listing
        .generations
        .iter()
        .map(|entry| entry.id.clone())
        .collect::<Vec<_>>();

    assert_eq!(
        listing.current,
        RuntimeCurrentPointer::Selected(first.clone())
    );
    assert!(ids.contains(&first) && ids.contains(&third.generation));
    assert_eq!(ids.len(), 2);
}

#[test]
fn a_build_creates_neither_the_store_nor_its_directories_while_it_prepares() {
    let fixture = Fixture::new();
    let store = fixture.store();

    let (outcome, existed) =
        while_a_build_prepares(&fixture, &store, || fixture.store_root().exists());

    assert!(!existed, "the store root existed during preparation");
    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert!(fixture.store_root().join("generations").is_dir());
}

#[test]
fn an_assembled_tree_is_complete_and_disappears_with_its_owner() {
    let fixture = Fixture::new();

    let tree = fixture.run(|build| build.assemble()).unwrap();
    let path = tree.path().to_path_buf();

    assert!(path.join("ripht-runtime.json").is_file());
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
    assert!(!fixture.store_root().exists());

    drop(tree);

    assert!(!path.exists());
    assert_eq!(fixture.scratch_entries(), Vec::<String>::new());
}

fn assert_assembly_refused(
    fixture: &Fixture,
    expected: impl FnOnce(&RuntimeAssemblyError) -> bool,
) {
    let store = fixture.store();

    match fixture.build_into(&store, None) {
        Err(RuntimeBuildError::Assembly(error)) => {
            assert!(expected(&error), "unexpected refusal: {error:?}");
        }
        other => panic!("expected an assembly refusal, got {other:?}"),
    }

    fixture.assert_untouched();
}

#[test]
fn a_missing_worker_is_refused() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.worker()).unwrap();

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::WorkerMissing { .. })
    });
}

#[test]
fn a_worker_without_execute_permission_is_refused() {
    let fixture = Fixture::new();

    fs::set_permissions(fixture.worker(), fs::Permissions::from_mode(0o644)).unwrap();

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::WorkerNotExecutable { .. })
    });
}

#[test]
fn a_worker_that_is_a_directory_is_refused() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.worker()).unwrap();
    fs::create_dir(fixture.worker()).unwrap();

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::WorkerNotRegular { .. })
    });
}

#[test]
fn an_empty_worker_is_refused() {
    let fixture = Fixture::new();

    fixture.set_worker(b"");

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::WorkerEmpty { .. })
    });
}

#[test]
fn tampered_provider_output_is_refused() {
    let fixture = Fixture::new();

    fixture.rewrite(
        "buildroot/build-manifest.json",
        "\"schema-version\": 1",
        "\"schema-version\": 2",
    );

    assert_assembly_refused(&fixture, |error| {
        matches!(
            error,
            RuntimeAssemblyError::ProviderOutput(
                StaticPhpCliOutputReadError::UnsupportedManifestSchema { .. }
            )
        )
    });
}

#[test]
fn provider_output_that_lacks_a_recipe_extension_is_refused() {
    let fixture = Fixture::with_extensions(&["swoole", "mbstring"], &["swoole"]);

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::ProviderOutput(_))
    });
}

#[test]
fn provider_output_from_another_provider_release_is_refused() {
    let fixture = Fixture::new();

    fixture.rewrite(
        "buildroot/build-manifest.json",
        "\"spc-version\": \"3.0.0-alpha1\"",
        "\"spc-version\": \"9.9.9\"",
    );

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::BuildLock(_))
    });
}

#[test]
fn a_prefix_that_loads_an_unlisted_extension_is_refused() {
    let fixture = Fixture::with_extensions(&["swoole"], &["swoole", "bcmath"]);

    assert_assembly_refused(&fixture, |error| {
        matches!(
            error,
            RuntimeAssemblyError::Prefix(StaticPhpCliPrefixError::UnexpectedRuntimeExtension {
                extension
            }) if extension == "bcmath"
        )
    });
}

#[test]
fn a_prefix_that_omits_a_listed_extension_is_refused() {
    let fixture = Fixture::with_extensions(&["swoole"], &[]);

    assert_assembly_refused(&fixture, |error| {
        matches!(
            error,
            RuntimeAssemblyError::Prefix(StaticPhpCliPrefixError::MissingRuntimeExtension {
                extension
            }) if extension == "swoole"
        )
    });
}

#[test]
fn a_license_export_without_its_summary_is_refused_after_the_prefix_exists() {
    let fixture = Fixture::new();

    fs::remove_file(fixture.license_export().join("SUMMARY.json")).unwrap();

    assert_assembly_refused(&fixture, |error| {
        matches!(error, RuntimeAssemblyError::Licenses(_))
    });
}

#[test]
fn a_build_interrupted_during_the_probe_leaves_nothing_visible_or_behind() {
    let mut fixture = Fixture::new();
    let store = fixture.store();
    let started = fixture.root.path().join("probe-started");
    let release = fixture.root.path().join("probe-release");

    write_executable(
        &fixture.workspace().join("buildroot/bin/php"),
        gated_php_script(&started, &release).as_bytes(),
    );

    fixture.probe = StaticPhpCliProbeExecution::new(
        Duration::from_millis(300),
        Duration::from_millis(100),
        1024 * 1024,
    )
    .unwrap();

    let result = fixture.build_into(&store, None);

    fs::write(&release, b"").unwrap();

    // The release exists only after the build returns, so the deadline always
    // ends the probe, whether or not the script reached its first line: the
    // first exec of the probe's fresh copy can outlast the deadline on a loaded
    // macOS host.
    assert!(
        matches!(
            &result,
            Err(RuntimeBuildError::Assembly(RuntimeAssemblyError::Prefix(
                StaticPhpCliPrefixError::InvalidRuntimeProbe { detail }
            ))) if detail.ends_with("timed_out")
        ),
        "{result:?}"
    );
    fixture.assert_untouched();
}
