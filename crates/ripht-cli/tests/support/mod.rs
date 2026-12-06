//! The fixtures shared by the `ripht-cli` command tests: runtime generations
//! and the external tools some tests run.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use ripht::advanced::build::{
    PhpRelease, REQUIRED_PHP_HEADERS, RuntimeActivationMode, RuntimeStore, RuntimeStoreError,
};
use ripht::advanced::runtime::{RuntimeBundle, RuntimeBundleError};
use ripht::build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeGenerationId, RuntimeRecipe,
};
use ripht::execution::PHP_VERSION;
use ripht::runtime::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests,
    RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfileMetadata,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use sha2::{Digest, Sha256};

/// A temporary directory removed on drop, even after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` cannot delete it and hides
/// that failure. Drop restores owner access to every directory, removes the tree,
/// and panics with the path when that fails, or reports it on stderr when the
/// thread is already panicking.
pub struct TempDirectory(PathBuf);

impl TempDirectory {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirectory {
    #[allow(
        clippy::disallowed_macros,
        reason = "Test fixture reports cleanup failures"
    )]
    fn drop(&mut self) {
        let Err(error) =
            make_directories_writable(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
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

pub fn ripht_command(directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ripht"));
    command
        .current_dir(directory)
        .env("RIPHT_HOME", directory.join(".ripht-test-home"))
        .env_remove("RIPHT_PHP_BUILD")
        .env_remove("RIPHT_RUNTIME_STORE")
        .env_remove("RIPHT_LEASE_FD");
    command
}

/// The external tool `variable` names, else an executable `name` on `PATH`.
///
/// # Panics
///
/// When neither exists and `RIPHT_REQUIRE_TOOLS`, a comma-separated list of
/// tool names, names `name`.
pub fn external_tool(variable: &str, name: &str) -> Option<PathBuf> {
    let found = std::env::var_os(variable)
        .map(PathBuf::from)
        .or_else(|| on_path(&std::env::var_os("PATH")?, name));
    found_or_required(
        found,
        &std::env::var("RIPHT_REQUIRE_TOOLS").unwrap_or_default(),
        name,
        &format!("set {variable} or put {name} on PATH"),
    )
}

/// The file `variable` names: a tool never on `PATH`, such as a PHP extension.
///
/// # Panics
///
/// As [`external_tool`].
pub fn external_file(variable: &str, name: &str) -> Option<PathBuf> {
    found_or_required(
        std::env::var_os(variable).map(PathBuf::from),
        &std::env::var("RIPHT_REQUIRE_TOOLS").unwrap_or_default(),
        name,
        &format!("set {variable}"),
    )
}

/// An executable `name` in one of the `PATH`-style list `path`'s directories.
fn on_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|directory| directory.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

/// `found`, else `None` once a note says how to provide `name`.
///
/// # Panics
///
/// When nothing was found and `required`, a comma-separated list of tool
/// names, names `name`.
#[allow(
    clippy::disallowed_macros,
    reason = "Test fixture reports unavailable test tools"
)]
fn found_or_required(
    found: Option<PathBuf>,
    required: &str,
    name: &str,
    remedy: &str,
) -> Option<PathBuf> {
    if found.is_none() {
        assert!(
            !required.split(',').any(|tool| tool.trim() == name),
            "RIPHT_REQUIRE_TOOLS requires {name}: {remedy}"
        );
        eprintln!("{name} not found: {remedy} to run the tests that need it");
    }
    found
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
    assert_eq!(report["ok"], ok, "{report}");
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
    php_version: &str,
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
        php_version,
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
/// profile record each requested extension as bundled with the linked PHP.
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
    // Read at compile time only when the fake worker is built, so a test binary
    // without the test-support feature still compiles this module.
    let Some(smoke_binary) = option_env!("CARGO_BIN_EXE_ripht-cli-test-worker") else {
        panic!("the fake worker is built with the test-support feature");
    };
    let smoke_binary = smoke_binary.replace('\'', "'\\''");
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
    let worker = format!(
        "#!/bin/sh\n{marker_line}{trace_line}{trace_config}RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION={PHP_VERSION} exec '{smoke_binary}' --worker normal\n"
    );

    write_bundle_files(root, baseline, worker.as_bytes(), PHP_VERSION);
}

/// Writes a bundle whose worker artifact is a copy of `worker`, the shape a
/// runtime takes when `ripht` itself is its worker, recording `php_version`.
pub fn write_bundle_with_worker_binary(root: &Path, worker: &Path, php_version: &str) {
    write_bundle_files(root, &[], &fs::read(worker).unwrap(), php_version);
}

fn write_bundle_files(root: &Path, baseline: &[&str], worker: &[u8], php_version: &str) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // The header list comes from the contract, never restated here, so a header
    // the contract adds reaches this fixture.
    for header in REQUIRED_PHP_HEADERS {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(
        root.join("prefix/include/php/main/php_version.h"),
        format!(
            "#define PHP_VERSION \"{php_version}\"\n#define PHP_VERSION_ID {}\n",
            PhpRelease::parse(php_version).unwrap().version_id()
        ),
    )
    .unwrap();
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
        php_version,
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
            Some(php_version.to_string()),
        )
        .unwrap()
    }))
    .unwrap();
    // The builder records the boost asm coroutine context exactly when the
    // generation includes the swoole extension.
    let swoole_coroutine_context = baseline.contains(&"swoole").then_some("boost asm");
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
                "php_version": php_version,
                "php_tarball": format!("php-{php_version}.tar.xz"),
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": &build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256(),
                "swoole_coroutine_context": swoole_coroutine_context
            }
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!("{:x}", Sha256::digest(fs::read(link_plan_path).unwrap()));
    fs::write(root.join("worker"), worker).unwrap();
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
        php_version,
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

/// A finished fake provider run and every input `ripht runtime build` takes.
///
/// The provider is a shell script whose digest the pin records, and the run's
/// output is a fixture in the shape Static PHP CLI writes. Nothing here runs SPC,
/// Docker, or the network.
pub struct ProviderRun {
    pub root: PathBuf,
    pub recipe: PathBuf,
    pub worker: PathBuf,
    pub provider: PathBuf,
    pub provider_pin: PathBuf,
    pub provider_output: PathBuf,
    pub license_export: PathBuf,
    pub compiler: PathBuf,
    pub sdk: Option<PathBuf>,
    pub scratch: PathBuf,
}

const RUN_PHP_VERSION: &str = "8.5.13";
const RUN_PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";
const RUN_CORE_EXTENSIONS: [&str; 12] = [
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

impl ProviderRun {
    /// Writes a run under `root`, which must exist.
    pub fn write(root: &Path) -> Self {
        let root = root.canonicalize().unwrap();
        let output = root.join("provider-output");

        for directory in [
            output.join("buildroot/bin"),
            output.join("buildroot/include/php/main"),
            output.join("buildroot/include/php/Zend"),
            output.join("buildroot/lib"),
            output.join("downloads"),
            output.join("source/php-src/main"),
            root.join("scratch"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }

        let recipe = RuntimeRecipe::builder(
            RUN_PHP_VERSION,
            RuntimeTargetTriple::new(compatible_runtime_target_triple()).unwrap(),
            ExtensionInputs {
                baseline: vec!["swoole".to_string()],
                ..ExtensionInputs::new()
            }
            .resolve()
            .unwrap(),
        )
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();

        write_run_output(&output);
        write_run_buildroot(&output, &run_php_script(&["swoole"]));

        let license_export = root.join("license-export");

        fs::create_dir(&license_export).unwrap();
        fs::write(
            license_export.join("SUMMARY.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "artifacts": {"php-src": {"license": "PHP-3.01", "dumped-at": null}},
                "summary": {}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            license_export.join("php-src_LICENSE.txt"),
            b"PHP License 3.01 fixture\n",
        )
        .unwrap();

        let provider = root.join("spc");
        let provider_bytes = b"#!/bin/sh\nexit 0\n";

        write_run_executable(&provider, provider_bytes);

        let pin = ProviderPin::new(
            "static-php-cli",
            RUN_PROVIDER_VERSION,
            RuntimeTargetTriple::new(provider_execution_target_triple()).unwrap(),
            format!("{:x}", Sha256::digest(provider_bytes)),
        )
        .unwrap();
        let provider_pin = root.join("provider-pin.json");

        fs::write(&provider_pin, serde_json::to_vec(&pin).unwrap()).unwrap();

        let recipe_path = root.join("recipe.json");

        fs::write(&recipe_path, recipe.to_json().unwrap()).unwrap();

        let worker = root.join("worker");

        write_run_executable(&worker, b"#!/bin/sh\nexit 0\n");

        let (compiler, sdk) = write_toolchain(&root);

        Self {
            recipe: recipe_path,
            worker,
            provider,
            provider_pin,
            provider_output: output,
            license_export,
            compiler,
            sdk,
            scratch: root.join("scratch"),
            root,
        }
    }

    /// The `ripht runtime build` arguments after `build`.
    pub fn arguments(&self) -> Vec<String> {
        let mut arguments = vec![
            ("--recipe", &self.recipe),
            ("--worker", &self.worker),
            ("--provider", &self.provider),
            ("--provider-pin", &self.provider_pin),
            ("--provider-output", &self.provider_output),
            ("--license-export", &self.license_export),
            ("--compiler", &self.compiler),
        ]
        .into_iter()
        .flat_map(|(flag, path)| [flag.to_owned(), path.to_str().unwrap().to_owned()])
        .collect::<Vec<_>>();

        if let Some(sdk) = &self.sdk {
            arguments.push("--sdk".to_owned());
            arguments.push(sdk.to_str().unwrap().to_owned());
        }

        arguments
    }

    /// Replaces the provider run's `bin/php` with `script`.
    pub fn set_php(&self, script: &str) {
        write_run_executable(
            &self.provider_output.join("buildroot/bin/php"),
            script.as_bytes(),
        );
    }

    /// Entries in the scratch directory the build was told to use.
    pub fn scratch_entries(&self) -> Vec<String> {
        fs::read_dir(&self.scratch)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}

/// A `bin/php` that reports `extensions` beside the core set and exits.
pub fn run_php_script(extensions: &[&str]) -> String {
    format!("#!/bin/sh\nprintf '%s' '{}'\n", run_probe_json(extensions))
}

/// A `bin/php` that creates `started`, waits for `release`, removes it, then
/// reports.
///
/// A probe still waiting when its directory is deleted never sees `release` and
/// outlives the test, so the test waits for `release` to disappear first.
pub fn gated_php_script(started: &Path, release: &Path) -> String {
    format!(
        "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{release}' ]; do /bin/sleep 0.05; done\nrm -f '{release}'\nprintf '%s' '{}'\n",
        started.display(),
        run_probe_json(&["swoole"]),
        release = release.display(),
    )
}

fn run_probe_json(extensions: &[&str]) -> String {
    serde_json::json!({
        "php_version": RUN_PHP_VERSION,
        "sapi": "cli",
        "zts": false,
        "extensions": extensions
            .iter()
            .chain(RUN_CORE_EXTENSIONS.iter())
            .collect::<Vec<_>>(),
    })
    .to_string()
}

fn write_run_executable(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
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

fn write_run_output(output: &Path) {
    fs::write(output.join("downloads/php.tar.xz"), b"php source").unwrap();
    fs::write(
        output.join("downloads/.cache.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "php-src": {
                "source": {
                    "cache_type": "archive",
                    "filename": "php.tar.xz",
                    "version": RUN_PHP_VERSION,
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
        output.join("buildroot/build-manifest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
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
                    "version": RUN_PHP_VERSION,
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

fn write_run_buildroot(output: &Path, php: &str) {
    let buildroot = output.join("buildroot");

    write_run_executable(&buildroot.join("bin/php"), php.as_bytes());

    let libs = format!("-L{}/lib -lphp -lstdc++", buildroot.display());
    let php_config = format!(
        "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"{libs}\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
        buildroot.display(),
    );

    write_run_executable(&buildroot.join("bin/php-config"), php_config.as_bytes());
    fs::write(
        buildroot.join("include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n#define SW_USE_ASM_CONTEXT 1\n",
    )
    .unwrap();
    fs::write(
        buildroot.join("include/php/main/php_version.h"),
        format!("#define PHP_VERSION \"{RUN_PHP_VERSION}\"\n#define PHP_VERSION_ID 80513\n"),
    )
    .unwrap();

    for header in REQUIRED_PHP_HEADERS {
        let path = buildroot.join("include/php").join(header);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture header\n").unwrap();
    }

    write_run_archive(
        &buildroot.join("lib/libphp.a"),
        &["zend_jit.o", "swoole_stdext.o"],
    );
    fs::write(output.join("source/php-src/main/main.c"), b"patched\n").unwrap();
}

/// The compiler, and on macOS the SDK, that `collect_static_php_cli_platform_inputs`
/// reads. The macOS compiler prints the path of a compiler-rt archive.
fn write_toolchain(root: &Path) -> (PathBuf, Option<PathBuf>) {
    let toolchain = root.join("toolchain");
    let compiler = toolchain.join("usr/bin/clang");

    fs::create_dir_all(compiler.parent().unwrap()).unwrap();

    if cfg!(target_os = "macos") {
        let compiler_rt = toolchain.join("usr/lib/clang/1/lib/darwin/libclang_rt.osx.a");
        let sdk = toolchain.join("sdk");

        fs::create_dir_all(compiler_rt.parent().unwrap()).unwrap();
        write_run_archive(&compiler_rt, &["builtins.o"]);
        write_run_executable(
            &compiler,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", compiler_rt.display()).as_bytes(),
        );
        fs::create_dir_all(sdk.join("System/Library/CoreServices")).unwrap();
        fs::write(sdk.join("SDKSettings.json"), b"{\"Version\":\"1\"}").unwrap();
        fs::write(sdk.join("SDKSettings.plist"), b"sdk-settings").unwrap();
        fs::write(
            sdk.join("System/Library/CoreServices/SystemVersion.plist"),
            b"system-version",
        )
        .unwrap();

        (compiler, Some(sdk))
    } else {
        write_run_executable(&compiler, b"#!/bin/sh\nexit 0\n");

        (compiler, None)
    }
}

fn write_run_archive(path: &Path, members: &[&str]) {
    use std::io::Write;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_tool_is_skipped_unless_required() {
        for required in ["", "phpunit", "composer-x,phpunit"] {
            assert_eq!(
                found_or_required(None, required, "composer", "set RIPHT_COMPOSER"),
                None
            );
        }
    }

    #[test]
    #[should_panic(expected = "RIPHT_REQUIRE_TOOLS requires composer: set RIPHT_COMPOSER")]
    fn an_absent_required_tool_fails() {
        found_or_required(None, "phpunit, composer", "composer", "set RIPHT_COMPOSER");
    }

    #[test]
    fn a_found_tool_is_used_whether_required_or_not() {
        let tool = PathBuf::from("/tools/composer.phar");
        for required in ["", "composer", "phpunit,composer"] {
            assert_eq!(
                found_or_required(
                    Some(tool.clone()),
                    required,
                    "composer",
                    "set RIPHT_COMPOSER"
                ),
                Some(tool.clone())
            );
        }
    }

    #[test]
    fn a_variable_names_the_tool_before_path() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        assert!(home.is_some());
        assert_eq!(external_tool("HOME", "sh"), home);
        assert_eq!(external_file("HOME", "home"), home);
    }

    #[test]
    fn path_holds_only_executable_files() {
        let directory = tempfile::tempdir().unwrap();
        let [plain, executable, nested] = ["plain", "executable", "nested"].map(|name| {
            let path = directory.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        });
        fs::write(plain.join("tool"), "").unwrap();
        fs::write(executable.join("tool"), "").unwrap();
        fs::set_permissions(executable.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(nested.join("tool")).unwrap();
        let path = |directories: &[&Path]| std::env::join_paths(directories).unwrap();

        assert_eq!(
            on_path(&path(&[&plain, &nested, &executable]), "tool"),
            Some(executable.join("tool"))
        );
        assert_eq!(on_path(&path(&[&plain, &nested]), "tool"), None);
        assert_eq!(on_path(&path(&[&executable]), "other"), None);
    }
}
