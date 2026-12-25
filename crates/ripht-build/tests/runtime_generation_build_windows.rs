//! A Windows generation assembled from a staged prefix artifact.
//!
//! The artifact is a fixture in the shape the Windows prefix job writes: the
//! prefix root with `include\`, `lib\`, `provider-licenses\`, and the recipe,
//! build lock and link plan that `record_static_php_cli_windows_provenance`
//! records from a fixture Static PHP CLI workspace. Nothing here runs SPC or PHP.

#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, BuildTree, PackageSourcePolicy, RuntimeAssemblyError, RuntimeBuildLock,
    RuntimeRecipe, StaticPhpCliWindowsProvenanceError, record_static_php_cli_windows_provenance,
};
use ripht_runtime_manifest::{
    ExtensionInputs, LINK_PLAN, ProviderPin, REQUIRED_PHP_HEADERS, RuntimeTargetTriple,
    WINDOWS_REQUIRED_PHP_HEADERS,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const PHP_VERSION: &str = "8.5.14";
const PHP_VERSION_ID: &str = "80514";
const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";
const SPC_VERSION: &str = "3.0.0-alpha1";
const SPC_COMMIT: &str = "47643b0d7cb79e875d82b77706671ea1cdfcc3c4";
const SPC_LIBS: &str = r#"/LIBPATH:"C:\spc\buildroot\lib" php8embed.lib zlib_a.lib kernel32.lib"#;

/// A recorded Windows prefix artifact, a worker, and an empty scratch directory.
struct Fixture {
    root: TempDir,
    recipe: RuntimeRecipe,
    build_lock: RuntimeBuildLock,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("ripht-build-windows-generation-")
            .tempdir()
            .unwrap();
        let recipe = recipe(PackageSourcePolicy::SourceOnly);
        let fixture_paths = FixturePaths(root.path().to_path_buf());

        write_workspace(&fixture_paths.workspace());
        write_prefix(&fixture_paths.artifact());
        fs::create_dir(fixture_paths.scratch()).unwrap();
        fs::copy(system_executable(), fixture_paths.worker()).unwrap();

        let build_lock = record_static_php_cli_windows_provenance(
            &recipe,
            &fixture_paths.workspace(),
            &fixture_paths.artifact(),
            provider(),
            SPC_LIBS,
        )
        .unwrap();

        Self {
            root,
            recipe,
            build_lock,
        }
    }

    fn paths(&self) -> FixturePaths {
        FixturePaths(self.root.path().to_path_buf())
    }

    fn assemble_with(&self, worker: &Path) -> Result<BuildTree, RuntimeAssemblyError> {
        BuildTree::from_prefix_artifact(&self.paths().artifact(), worker, &self.paths().scratch())
    }

    fn assemble(&self) -> Result<BuildTree, RuntimeAssemblyError> {
        self.assemble_with(&self.paths().worker())
    }

    fn edit_plan(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.paths().artifact().join("lib").join(LINK_PLAN);
        let mut plan: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(&mut plan);
        fs::write(path, plan.to_string()).unwrap();
    }

    /// Asserts that a refused assembly left nothing in the scratch directory.
    fn assert_refused(&self, result: Result<BuildTree, RuntimeAssemblyError>, code: &str) {
        let error = result.unwrap_err();

        assert_eq!(error.code(), code, "{error}");
        assert_eq!(
            fs::read_dir(self.paths().scratch()).unwrap().count(),
            0,
            "{error}"
        );
    }
}

struct FixturePaths(PathBuf);

impl FixturePaths {
    fn workspace(&self) -> PathBuf {
        self.0.join("workspace")
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }

    fn scratch(&self) -> PathBuf {
        self.0.join("scratch")
    }

    fn worker(&self) -> PathBuf {
        self.0.join("worker.exe")
    }

    fn provenance(&self, name: &str) -> PathBuf {
        self.artifact().join("ripht").join(name)
    }
}

fn recipe(policy: PackageSourcePolicy) -> RuntimeRecipe {
    let extensions = ExtensionInputs {
        baseline: vec!["zlib".to_string()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .unwrap();

    RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new(WINDOWS_TARGET).unwrap(),
        extensions,
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(policy)
    .build()
    .unwrap()
}

fn provider() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        format!("{SPC_VERSION}+source.{SPC_COMMIT}"),
        RuntimeTargetTriple::new(WINDOWS_TARGET).unwrap(),
        "e".repeat(64),
    )
    .unwrap()
}

/// An executable that is not Ripht: it refuses the probe's arguments.
fn system_executable() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32")
        .join("where.exe")
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// A finished Static PHP CLI run in the shape a Windows build leaves it.
fn write_workspace(workspace: &Path) {
    write(
        &workspace.join("buildroot").join("build-manifest.json"),
        &serde_json::to_vec_pretty(&json!({
            "schema-version": 1,
            "spc-version": SPC_VERSION,
            "target": {"platform": "windows-x86_64", "libc": null},
            "packages": [
                {"name":"php", "type":"target", "artifact":"php-src"},
                {"name":"zlib", "type":"library", "artifact":"zlib"},
                {"name":"ext-zlib", "type":"php-extension", "artifact":null}
            ],
            "targets": {"php": {
                "version": PHP_VERSION,
                "thread-safety": "nts",
                "sapis": ["embed"],
                "extensions": {"all": ["zlib"], "static": ["zlib"], "shared": []}
            }}
        }))
        .unwrap(),
    );
    let downloads = workspace.join("downloads");
    write(&downloads.join("php-8.5.14.tar.gz"), b"php source");
    write(&downloads.join("zlib-1.4.tar.gz"), b"zlib source");
    write(
        &downloads.join(".cache.json"),
        &serde_json::to_vec_pretty(&json!({
            "php-src": {"source": {
                "cache_type": "archive",
                "filename": "php-8.5.14.tar.gz",
                "version": PHP_VERSION,
                "config": {"domain": "https://www.php.net"},
                "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\PhpRelease"
            }},
            "zlib": {"source": {
                "cache_type": "archive",
                "filename": "zlib-1.4.tar.gz",
                "version": "1.4",
                "config": {"repo": "madler/zlib"},
                "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\GitHubRelease"
            }}
        }))
        .unwrap(),
    );
    write(
        &workspace
            .join("source")
            .join("php-src")
            .join("main")
            .join("main.c"),
        b"patched main.c",
    );
}

/// A staged Windows prefix root before its provenance is recorded.
fn write_prefix(artifact: &Path) {
    let include = artifact.join("include").join("php");
    for header in REQUIRED_PHP_HEADERS
        .into_iter()
        .chain(WINDOWS_REQUIRED_PHP_HEADERS)
        .chain(["main/php_config.h"])
    {
        write(&include.join(header), b"/* header */\n");
    }
    write(
        &include.join("main").join("php_version.h"),
        format!("#define PHP_VERSION \"{PHP_VERSION}\"\n#define PHP_VERSION_ID {PHP_VERSION_ID}\n")
            .as_bytes(),
    );
    write(&artifact.join("lib").join("php8embed.lib"), b"php8embed");
    write(&artifact.join("lib").join("zlib_a.lib"), b"zlib");
    fs::create_dir_all(artifact.join("ripht")).unwrap();

    let licenses = artifact.join("provider-licenses");
    write(
        &licenses.join("SUMMARY.json"),
        &serde_json::to_vec_pretty(&json!({
            "artifacts": {
                "php-src": {"license": "PHP-3.01"},
                "zlib": {"license": "Zlib"}
            },
            "summary": {}
        }))
        .unwrap(),
    );
    write(&licenses.join("php-src_LICENSE.txt"), b"PHP license\n");
    write(&licenses.join("zlib_LICENSE.txt"), b"zlib license\n");
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn recorded_provenance_binds_the_plan_to_the_recipe_lock_and_provider() {
    let fixture = Fixture::new();
    let paths = fixture.paths();

    assert_eq!(
        RuntimeRecipe::from_json(
            &fs::read_to_string(paths.provenance("ripht-recipe.json")).unwrap()
        )
        .unwrap(),
        fixture.recipe
    );
    let lock_json = fs::read_to_string(paths.provenance("build-lock.json")).unwrap();
    assert_eq!(
        RuntimeBuildLock::from_json(&lock_json).unwrap(),
        fixture.build_lock
    );
    assert_eq!(fixture.build_lock.provider(), &provider());
    let plan: Value =
        serde_json::from_slice(&fs::read(paths.artifact().join("lib").join(LINK_PLAN)).unwrap())
            .unwrap();
    let source = &plan["source_inputs"];
    assert_eq!(plan["schema_version"], 6);
    assert_eq!(source["php_version"], PHP_VERSION);
    assert_eq!(source["php_tarball_hash"], sha256(b"php source"));
    assert_eq!(source["build_lock_sha256"], sha256(lock_json.as_bytes()));
    assert_eq!(source["staticphp_builder_sha256"], "e".repeat(64));
    assert_eq!(
        source["patched_files_sha256"].as_str().map(str::len),
        Some(64)
    );
}

#[test]
fn provenance_is_never_recorded_twice_or_for_another_target() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let record = |recipe: &RuntimeRecipe| {
        record_static_php_cli_windows_provenance(
            recipe,
            &paths.workspace(),
            &paths.artifact(),
            provider(),
            SPC_LIBS,
        )
    };

    assert!(matches!(
        record(&fixture.recipe).unwrap_err(),
        StaticPhpCliWindowsProvenanceError::Exists { path } if path == paths.provenance("ripht-recipe.json")
    ));
    let linux = RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new("x86_64-unknown-linux-gnu").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    assert!(matches!(
        record(&linux).unwrap_err(),
        StaticPhpCliWindowsProvenanceError::UnsupportedTarget { .. }
    ));
}

#[test]
fn an_artifact_that_passes_every_check_reaches_the_worker_probe() {
    let fixture = Fixture::new();

    let error = fixture.assemble().unwrap_err();

    assert!(
        matches!(error, RuntimeAssemblyError::WorkerProbe { .. }),
        "{error}"
    );
    fixture.assert_refused(Err(error), "worker_invalid");
}

#[test]
fn an_artifact_without_its_recipe_or_build_lock_is_refused() {
    for name in ["ripht-recipe.json", "build-lock.json"] {
        let fixture = Fixture::new();
        fs::remove_file(fixture.paths().provenance(name)).unwrap();

        let result = fixture.assemble();

        assert!(
            matches!(&result, Err(RuntimeAssemblyError::PrefixFileMissing { path }) if path.ends_with(name)),
            "{result:?}"
        );
        fixture.assert_refused(result, "prefix_invalid");
    }
}

#[test]
fn a_build_lock_for_another_recipe_is_refused() {
    let fixture = Fixture::new();
    fs::write(
        fixture.paths().provenance("ripht-recipe.json"),
        recipe(PackageSourcePolicy::PreferBinary).to_json().unwrap(),
    )
    .unwrap();

    let result = fixture.assemble();

    assert!(
        matches!(result, Err(RuntimeAssemblyError::PrefixBuildLock(_))),
        "{result:?}"
    );
    fixture.assert_refused(result, "prefix_invalid");
}

#[test]
fn a_plan_bound_to_another_build_lock_is_refused() {
    let fixture = Fixture::new();
    fixture.edit_plan(|plan| plan["source_inputs"]["build_lock_sha256"] = json!("0".repeat(64)));

    let result = fixture.assemble();

    assert!(
        matches!(
            result,
            Err(RuntimeAssemblyError::PrefixSourceMismatch {
                field: "build_lock_sha256"
            })
        ),
        "{result:?}"
    );
    fixture.assert_refused(result, "prefix_invalid");
}

#[test]
fn a_plan_of_an_older_schema_is_refused() {
    let fixture = Fixture::new();
    fixture.edit_plan(|plan| plan["schema_version"] = json!(5));

    let result = fixture.assemble();

    assert!(
        matches!(&result, Err(RuntimeAssemblyError::PrefixContract { detail, .. }) if detail.contains("RIPHT_LINK_PLAN_OUTDATED")),
        "{result:?}"
    );
    fixture.assert_refused(result, "prefix_invalid");
}

#[test]
fn a_prefix_without_a_required_header_is_refused() {
    let fixture = Fixture::new();
    fs::remove_file(
        fixture
            .paths()
            .artifact()
            .join("include")
            .join("php")
            .join("sapi")
            .join("cli")
            .join("cli.h"),
    )
    .unwrap();

    let result = fixture.assemble();

    assert!(
        matches!(&result, Err(RuntimeAssemblyError::PrefixContract { detail, .. }) if detail.contains("sapi/cli/cli.h")),
        "{result:?}"
    );
    fixture.assert_refused(result, "prefix_invalid");
}

#[test]
fn a_worker_without_an_exe_name_is_refused() {
    let fixture = Fixture::new();
    let worker = fixture.root.path().join("worker.bin");
    fs::copy(system_executable(), &worker).unwrap();

    let result = fixture.assemble_with(&worker);

    assert!(
        matches!(
            result,
            Err(RuntimeAssemblyError::WorkerNotExecutable { .. })
        ),
        "{result:?}"
    );
    fixture.assert_refused(result, "worker_invalid");
}

/// Runs `command` with its output in files under `root`, failing after 30 s.
#[cfg(feature = "cli")]
fn run_within_deadline(mut command: std::process::Command, root: &Path) -> (bool, String, String) {
    use std::time::{Duration, Instant};

    let stdout = root.join("stdout.txt");
    let stderr = root.join("stderr.txt");
    let mut child = command
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("ripht-prefix did not finish within 30 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    (
        status.success(),
        fs::read_to_string(stdout).unwrap(),
        fs::read_to_string(stderr).unwrap(),
    )
}

#[cfg(feature = "cli")]
#[test]
fn stage_windows_records_the_provenance_of_a_staged_prefix() {
    let root = tempfile::tempdir().unwrap();
    let paths = FixturePaths(root.path().to_path_buf());
    write_workspace(&paths.workspace());
    write_prefix(&paths.artifact());
    let recipe_path = root.path().join("recipe.json");
    fs::write(
        &recipe_path,
        recipe(PackageSourcePolicy::SourceOnly).to_json().unwrap(),
    )
    .unwrap();
    let libs_path = root.path().join("spc-config-libs.txt");
    fs::write(&libs_path, format!("{SPC_LIBS}\r\n")).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ripht-prefix"));
    command
        .arg("stage-windows")
        .arg("--recipe")
        .arg(&recipe_path)
        .arg("--workspace")
        .arg(paths.workspace())
        .args(["--provider-version", SPC_VERSION])
        .args(["--provider-source-commit", SPC_COMMIT])
        .args(["--provider-source-sha256", &"e".repeat(64)])
        .arg("--spc-libs")
        .arg(&libs_path)
        .arg("--prefix")
        .arg(paths.artifact());

    let (ok, stdout, stderr) = run_within_deadline(command, root.path());

    assert!(ok, "{stderr}");
    let printed: Value = serde_json::from_str(&stdout).unwrap();
    let build_lock = RuntimeBuildLock::from_json(
        &fs::read_to_string(paths.provenance("build-lock.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(build_lock.provider(), &provider());
    assert_eq!(
        printed["build_lock"],
        serde_json::to_value(&build_lock).unwrap()
    );
    assert!(paths.artifact().join("lib").join(LINK_PLAN).is_file());
}
