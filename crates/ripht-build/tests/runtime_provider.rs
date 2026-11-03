use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ripht_build::{
    BuildSapi, PackageSourcePolicy, ProviderCommandExecution, ProviderCommandExecutionError,
    ProviderExecutableError, ProviderPlanError, RuntimeRecipe, StaticPhpCliProvider,
};
use ripht_runtime_manifest::{ExtensionInputs, ProviderPin, RuntimeTargetTriple};
use sha2::{Digest, Sha256};

static TEST_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let id = TEST_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ripht-runtime-provider-{name}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn new_relative(name: &str) -> Self {
        let id = TEST_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from("target").join(format!(
            "ripht-runtime-provider-{name}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn target(triple: &str) -> RuntimeTargetTriple {
    RuntimeTargetTriple::new(triple).unwrap()
}

fn host_target() -> RuntimeTargetTriple {
    let triple = match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        target_environment(),
    ) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
    };
    target(triple)
}

fn runtime_target() -> RuntimeTargetTriple {
    let triple = match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        _ => panic!("unsupported test target"),
    };
    target(triple)
}

fn spc_runtime_target() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") | ("x86_64", "macos") => "native-macos",
        ("aarch64", "linux") => "aarch64-linux-musl",
        ("x86_64", "linux") => "x86_64-linux-musl",
        _ => panic!("unsupported test target"),
    }
}

fn foreign_target() -> RuntimeTargetTriple {
    if std::env::consts::ARCH == "aarch64" {
        target("x86_64-apple-darwin")
    } else {
        target("aarch64-apple-darwin")
    }
}

const fn target_environment() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn write_executable(directory: &TestDirectory, bytes: &[u8]) -> PathBuf {
    let path = directory.path().join("spc");
    fs::write(&path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

fn pin(bytes: &[u8], target: RuntimeTargetTriple) -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        target,
        format!("{:x}", Sha256::digest(bytes)),
    )
    .unwrap()
}

#[cfg(unix)]
fn native_provider_bytes() -> Vec<u8> {
    [Path::new("/usr/bin/true"), Path::new("/bin/true")]
        .into_iter()
        .find_map(|path| fs::read(path).ok())
        .expect("the Unix test host must provide true")
}

#[cfg(unix)]
fn provider_execution() -> ProviderCommandExecution {
    ProviderCommandExecution::new(Duration::from_secs(5), Duration::from_secs(1), 4096).unwrap()
}

#[cfg(unix)]
fn looping_provider_bytes() -> Vec<u8> {
    [Path::new("/usr/bin/yes"), Path::new("/bin/yes")]
        .into_iter()
        .find_map(|path| fs::read(path).ok())
        .expect("the Unix test host must provide yes")
}

#[cfg(unix)]
fn short_provider_execution() -> ProviderCommandExecution {
    ProviderCommandExecution::new(Duration::from_millis(500), Duration::from_millis(100), 4096)
        .unwrap()
}

fn recipe(target: RuntimeTargetTriple) -> RuntimeRecipe {
    RuntimeRecipe::builder(
        "8.5.12",
        target,
        ExtensionInputs {
            baseline: vec!["swoole".into(), "opcache".into()],
            composer_required: vec!["ext-curl".into()],
            explicit_additions: vec![],
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .package("libjpeg")
    .package_source_policy(PackageSourcePolicy::PreferBinary)
    .configuration_file_path("/etc/php: #literal")
    .unwrap()
    .configuration_scan_directory("/etc/php/conf.d")
    .unwrap()
    .build()
    .unwrap()
}

#[test]
fn executable_requires_exact_provider_target_and_digest() {
    let directory = TestDirectory::new("executable");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let host = host_target();
    let provider = StaticPhpCliProvider::open(&executable, pin(bytes, host.clone())).unwrap();

    assert_ne!(provider.executable(), executable.canonicalize().unwrap());
    assert_eq!(fs::read(provider.executable()).unwrap(), bytes);
    provider.validate().unwrap();

    assert!(matches!(
        StaticPhpCliProvider::open(&executable, pin(bytes, foreign_target())).unwrap_err(),
        ProviderExecutableError::HostTargetMismatch { .. }
    ));
    assert!(matches!(
        StaticPhpCliProvider::open(&executable, pin(b"other bytes", host.clone())).unwrap_err(),
        ProviderExecutableError::DigestMismatch { .. }
    ));

    let wrong_provider = ProviderPin::new(
        "another-provider",
        "1.0.0",
        host.clone(),
        format!("{:x}", Sha256::digest(bytes)),
    )
    .unwrap();
    assert!(matches!(
        StaticPhpCliProvider::open(&executable, wrong_provider).unwrap_err(),
        ProviderExecutableError::UnexpectedProvider { .. }
    ));
}

#[cfg(unix)]
#[test]
fn executable_rejects_symlinks_and_missing_execute_permission() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let directory = TestDirectory::new("file-shape");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let non_file = directory.path().join("spc-directory");
    fs::create_dir(&non_file).unwrap();
    let link = directory.path().join("spc-link");
    symlink(&executable, &link).unwrap();
    let host = host_target();

    assert!(matches!(
        StaticPhpCliProvider::open(&link, pin(bytes, host.clone())).unwrap_err(),
        ProviderExecutableError::SymbolicLink { .. }
    ));
    assert!(matches!(
        StaticPhpCliProvider::open(&non_file, pin(bytes, host.clone())).unwrap_err(),
        ProviderExecutableError::NotRegularFile { .. }
    ));

    fs::set_permissions(&executable, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        StaticPhpCliProvider::open(&executable, pin(bytes, host)).unwrap_err(),
        ProviderExecutableError::NotExecutable { .. }
    ));
}

#[test]
fn plan_is_deterministic_and_never_builds_a_shell_command() {
    let directory = TestDirectory::new("plan");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let host = host_target();
    let provider = StaticPhpCliProvider::open(executable, pin(bytes, host.clone())).unwrap();
    let recipe = recipe(runtime_target());
    let working_directory = fs::canonicalize(directory.path()).unwrap();
    let first = provider
        .plan(&recipe, directory.path(), "inputs/craft.yml")
        .unwrap();
    let second = provider
        .plan(&recipe, directory.path(), "inputs/craft.yml")
        .unwrap();

    assert_eq!(first, second);
    assert_eq!(
        first.craft(),
        concat!(
            "php-version: \"8.5.12\"\n",
            "clean-build: true\n",
            "extensions:\n",
            "  - \"curl\"\n",
            "  - \"opcache\"\n",
            "  - \"swoole\"\n",
            "packages:\n",
            "  - \"libjpeg\"\n",
            "sapi:\n",
            "  - \"cli\"\n",
            "  - \"embed\"\n",
            "build-options:\n",
            "  with-config-file-path: \"/etc/php: #literal\"\n",
            "  with-config-file-scan-dir: \"/etc/php/conf.d\"\n",
            "download-options:\n",
            "  prefer-binary: true\n",
            "craft-options:\n",
            "  doctor: true\n",
            "  download: true\n",
        )
    );
    assert_eq!(first.command().provider(), provider.pin());
    assert_eq!(
        first.command().arguments(),
        &[
            OsString::from("craft"),
            OsString::from("--no-interaction"),
            working_directory.join("inputs/craft.yml").into_os_string(),
        ]
    );
    assert_eq!(first.command().current_directory(), working_directory);
    assert_eq!(
        fs::read(first.craft_path()).unwrap(),
        first.craft().as_bytes()
    );
    assert_eq!(
        first.command().environment(),
        &BTreeMap::from([
            (
                OsString::from("CMAKE_PREFIX_PATH"),
                working_directory.join("buildroot").into_os_string(),
            ),
            (
                OsString::from("PKG_CONFIG_PATH"),
                working_directory
                    .join("buildroot/lib/pkgconfig")
                    .into_os_string(),
            ),
            (
                OsString::from("SPC_TARGET"),
                OsString::from(spc_runtime_target()),
            ),
        ])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_refuses_a_replaced_staged_craft_manifest() {
    let directory = TestDirectory::new("craft-replacement");
    let bytes = native_provider_bytes();
    let executable = write_executable(&directory, &bytes);
    let provider = StaticPhpCliProvider::open(executable, pin(&bytes, host_target())).unwrap();
    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();
    let retired = directory.path().join("retired-craft.yml");
    fs::rename(plan.craft_path(), &retired).unwrap();
    fs::write(plan.craft_path(), b"replacement: true\n").unwrap();

    let result = plan
        .command()
        .execute(&provider_execution())
        .await
        .unwrap_err();

    assert!(matches!(
        result,
        ProviderCommandExecutionError::CraftManifestChanged { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn command_child_consumes_the_exact_private_craft_bytes() {
    let directory = TestDirectory::new("craft-child-consumption");
    let bytes = b"#!/bin/sh\nlast=\nfor argument do last=$argument; done\ncat \"$last\"\n";
    let executable = write_executable(&directory, bytes);
    let provider = StaticPhpCliProvider::open(executable, pin(bytes, host_target())).unwrap();
    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();

    let output = plan.command().execute(&provider_execution()).await.unwrap();

    assert!(output.is_success());
    assert_eq!(output.stdout(), plan.craft().as_bytes());
}

#[cfg(unix)]
#[tokio::test]
async fn command_refuses_a_replaced_working_directory() {
    let directory = TestDirectory::new("working-directory-replacement");
    let bytes = native_provider_bytes();
    let executable = write_executable(&directory, &bytes);
    let provider = StaticPhpCliProvider::open(executable, pin(&bytes, host_target())).unwrap();
    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();
    let retired = directory.path().with_extension("retired");
    fs::rename(directory.path(), &retired).unwrap();
    fs::create_dir(directory.path()).unwrap();

    let result = plan
        .command()
        .execute(&provider_execution())
        .await
        .unwrap_err();

    fs::remove_dir(directory.path()).unwrap();
    fs::rename(&retired, directory.path()).unwrap();
    assert!(matches!(
        result,
        ProviderCommandExecutionError::WorkingDirectoryChanged { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn command_revalidates_craft_manifest_after_execution() {
    let directory = TestDirectory::new("craft-post-execution-replacement");
    let bytes = looping_provider_bytes();
    let executable = write_executable(&directory, &bytes);
    let provider = StaticPhpCliProvider::open(executable, pin(&bytes, host_target())).unwrap();
    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();
    let craft_path = plan.craft_path().to_path_buf();
    let replacement = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let retired = craft_path.with_extension("retired");
        fs::rename(&craft_path, retired).unwrap();
        fs::write(craft_path, b"replacement: true\n").unwrap();
    });

    let result = plan
        .command()
        .execute(&short_provider_execution())
        .await
        .unwrap_err();
    replacement.join().unwrap();

    assert!(matches!(
        result,
        ProviderCommandExecutionError::CraftManifestChanged { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn command_revalidates_working_directory_after_execution() {
    let directory = TestDirectory::new("working-directory-post-execution-replacement");
    let bytes = looping_provider_bytes();
    let executable = write_executable(&directory, &bytes);
    let provider = StaticPhpCliProvider::open(executable, pin(&bytes, host_target())).unwrap();
    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();
    let working_directory = directory.path().to_path_buf();
    let retired = directory.path().with_extension("retired");
    let replacement = std::thread::spawn({
        let retired = retired.clone();
        move || {
            std::thread::sleep(Duration::from_millis(50));
            fs::rename(&working_directory, retired).unwrap();
            fs::create_dir(working_directory).unwrap();
        }
    });

    let result = plan
        .command()
        .execute(&short_provider_execution())
        .await
        .unwrap_err();
    replacement.join().unwrap();

    fs::remove_dir(directory.path()).unwrap();
    fs::rename(&retired, directory.path()).unwrap();
    assert!(matches!(
        result,
        ProviderCommandExecutionError::WorkingDirectoryChanged { .. }
    ));
}

#[test]
fn plan_refuses_unstaged_source_overrides_and_foreign_targets() {
    let directory = TestDirectory::new("plan-refusal");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let host = host_target();
    let provider = StaticPhpCliProvider::open(executable, pin(bytes, host.clone())).unwrap();
    let recipe_with_override = RuntimeRecipe::builder(
        "8.5.12",
        runtime_target(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override("php-src", "https://example.com/php.tar.xz", "1".repeat(64))
    .unwrap()
    .build()
    .unwrap();

    assert!(matches!(
        provider
            .plan(&recipe_with_override, directory.path(), "craft.yml")
            .unwrap_err(),
        ProviderPlanError::SourceOverridesRequireStaging { count: 1 }
    ));
    assert!(matches!(
        provider
            .plan(
                &recipe(target("x86_64-apple-darwin")),
                directory.path(),
                "craft.yml",
            )
            .unwrap_err(),
        ProviderPlanError::RecipeTargetMismatch { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn plan_stages_exact_source_override_bytes() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TestDirectory::new("source-override");
    let provider_bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, provider_bytes);
    let host = host_target();
    let provider =
        StaticPhpCliProvider::open(executable, pin(provider_bytes, host.clone())).unwrap();
    let source_bytes = b"reviewed openssl source";
    let source = directory.path().join("openssl.tar.gz");
    fs::write(&source, source_bytes).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.12",
        runtime_target(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override(
        "openssl",
        "https://example.com/openssl.tar.gz",
        format!("{:x}", Sha256::digest(source_bytes)),
    )
    .unwrap()
    .build()
    .unwrap();
    let archives = BTreeMap::from([("openssl".to_string(), source.clone())]);

    let plan = provider
        .plan_with_source_archives(&recipe, directory.path(), "craft.yml", &archives)
        .unwrap();
    let location = plan.source_locations().get("openssl").unwrap();
    assert!(location.starts_with("file:///"));
    assert!(location.ends_with("openssl.tar.gz"));
    assert!(!location.contains(source.to_str().unwrap()));
    assert!(
        plan.craft()
            .contains(&format!("    - \"openssl:{location}\"\ncraft-options:"))
    );

    fs::write(&source, b"replaced bytes").unwrap();
    let staged = Path::new(location.strip_prefix("file://").unwrap());
    assert_eq!(fs::read(staged).unwrap(), source_bytes);
    let child = std::process::Command::new("/bin/cat")
        .arg(staged)
        .output()
        .unwrap();
    assert!(child.status.success());
    assert_eq!(child.stdout, source_bytes);

    fs::set_permissions(staged.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(staged, staged.with_extension("retired")).unwrap();
    fs::write(staged, b"foreign staged bytes").unwrap();

    let error = plan
        .command()
        .execute(&provider_execution())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProviderCommandExecutionError::SourceArchiveChanged { .. }
    ));
}

#[test]
fn source_override_requires_a_provider_archive_suffix() {
    let directory = TestDirectory::new("source-override-format");
    let provider_bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, provider_bytes);
    let provider =
        StaticPhpCliProvider::open(executable, pin(provider_bytes, host_target())).unwrap();
    let source_bytes = b"reviewed source";
    let source = directory.path().join("openssl.source");
    fs::write(&source, source_bytes).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.12",
        runtime_target(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override(
        "openssl",
        "https://example.com/openssl.source",
        format!("{:x}", Sha256::digest(source_bytes)),
    )
    .unwrap()
    .build()
    .unwrap();

    let error = provider
        .plan_with_source_archives(
            &recipe,
            directory.path(),
            "craft.yml",
            &BTreeMap::from([("openssl".to_string(), source)]),
        )
        .unwrap_err();

    assert!(matches!(
        error,
        ProviderPlanError::UnsupportedSourceArchiveFormat { .. }
    ));
}

#[test]
fn source_override_staging_rejects_incomplete_or_wrong_inputs() {
    let directory = TestDirectory::new("source-override-refusal");
    let provider_bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, provider_bytes);
    let host = host_target();
    let provider =
        StaticPhpCliProvider::open(executable, pin(provider_bytes, host.clone())).unwrap();
    let source = directory.path().join("openssl.tar.gz");
    fs::write(&source, b"wrong source").unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.12",
        runtime_target(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .source_override(
        "openssl",
        "https://example.com/openssl.tar.gz",
        format!("{:x}", Sha256::digest(b"expected source")),
    )
    .unwrap()
    .build()
    .unwrap();

    assert!(matches!(
        provider
            .plan_with_source_archives(&recipe, directory.path(), "craft.yml", &BTreeMap::new(),)
            .unwrap_err(),
        ProviderPlanError::MissingSourceArchive { .. }
    ));
    assert!(matches!(
        provider
            .plan_with_source_archives(
                &recipe,
                directory.path(),
                "craft.yml",
                &BTreeMap::from([("openssl".to_string(), source)]),
            )
            .unwrap_err(),
        ProviderPlanError::SourceArchiveDigestMismatch { .. }
    ));
}

#[test]
fn plan_uses_the_private_reviewed_copy_after_the_source_is_replaced() {
    let directory = TestDirectory::new("plan-revalidation");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let host = host_target();
    let provider = StaticPhpCliProvider::open(&executable, pin(bytes, host.clone())).unwrap();

    fs::write(&executable, b"replaced static php cli").unwrap();

    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();
    assert_eq!(fs::read(provider.executable()).unwrap(), bytes);
    assert_eq!(plan.command().provider(), provider.pin());
}

#[test]
fn relative_working_directory_is_resolved_once() {
    let directory = TestDirectory::new_relative("relative-plan");
    let bytes = b"reviewed static php cli";
    let executable = write_executable(&directory, bytes);
    let host = host_target();
    let provider = StaticPhpCliProvider::open(executable, pin(bytes, host.clone())).unwrap();

    let plan = provider
        .plan(&recipe(runtime_target()), directory.path(), "craft.yml")
        .unwrap();

    assert!(plan.command().current_directory().is_absolute());
    assert_eq!(
        plan.craft_path(),
        plan.command().current_directory().join("craft.yml")
    );
    assert!(
        plan.command()
            .environment()
            .iter()
            .filter(|(name, _)| name.as_os_str() != "SPC_TARGET")
            .map(|(_, path)| path)
            .all(|path| Path::new(path).is_absolute())
    );
    assert_eq!(
        plan.command().environment().get(OsStr::new("SPC_TARGET")),
        Some(&OsString::from(spc_runtime_target()))
    );
}
