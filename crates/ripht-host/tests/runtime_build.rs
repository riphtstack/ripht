#![cfg(all(unix, any(target_os = "linux", target_os = "macos")))]

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, PackageSourcePolicy, RuntimeActivationMode, RuntimeGenerationId,
    RuntimeGenerationStore, RuntimePublicationDisposition, RuntimePublicationError,
    RuntimePublicationStoreError, RuntimeRecipe, StaticPhpCliPlatformInputs, StaticPhpCliProvider,
    ingest_static_php_cli_licenses, materialize_static_php_cli_prefix, read_static_php_cli_output,
};
use ripht_host::RuntimeBundle;
use ripht_runtime_manifest::{
    ExtensionInputs, ProviderPin, REQUIRED_PHP_HEADERS, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use serde_json::json;
use sha2::{Digest, Sha256};

mod support;

use support::{TempDirectory, tempdir};

const PHP_VERSION: &str = "8.5.12";
const PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";

struct BuildFixture {
    root: TempDirectory,
    workspace: PathBuf,
    provider: StaticPhpCliProvider,
    recipe: RuntimeRecipe,
}

impl BuildFixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let buildroot = workspace.join("buildroot");
        let downloads = workspace.join("downloads");

        for directory in [
            buildroot.join("bin"),
            buildroot.join("include/php/main"),
            buildroot.join("include/php/Zend"),
            buildroot.join("lib"),
            downloads.clone(),
            workspace.join("source/php-src/main"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }

        let extensions = ExtensionInputs {
            baseline: vec!["swoole".to_string()],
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

        Self::write_provider_output(&workspace);
        Self::write_buildroot(&workspace);

        let executable = root.path().join("spc");
        let executable_bytes = b"#!/bin/sh\nexit 0\n";
        fs::write(&executable, executable_bytes).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let pin = ProviderPin::new(
            "static-php-cli",
            PROVIDER_VERSION,
            RuntimeTargetTriple::new(execution_target()).unwrap(),
            sha256(executable_bytes),
        )
        .unwrap();
        let provider = StaticPhpCliProvider::open(&executable, pin).unwrap();

        Self {
            root,
            workspace,
            provider,
            recipe,
        }
    }

    fn construct_generation(&self, stage: &Path) -> BuildEvidence {
        let output = read_static_php_cli_output(&self.recipe, &self.workspace).unwrap();
        assert_eq!(output.provider_version(), "3.0.0-alpha1");
        assert_eq!(output.artifacts().len(), 1);
        assert_eq!(output.artifacts()[0].name(), "php-src");

        let build_lock = self.provider.build_lock(&self.recipe, output).unwrap();
        let prefix = materialize_static_php_cli_prefix(
            &self.recipe,
            &build_lock,
            &self.workspace,
            &stage.join("prefix"),
            &self.platform_inputs(),
        )
        .unwrap();

        let php = fs::read(prefix.path().join("bin/php")).unwrap();
        let worker = b"#!/bin/sh\nexit 0\n";
        write_executable(&stage.join("php"), &php);
        write_executable(&stage.join("worker"), worker);

        let build_lock_sha256 = build_lock.sha256().unwrap();
        let metadata = RuntimeProfileMetadata::new(
            format!("sha256:{build_lock_sha256}"),
            &build_lock_sha256,
            self.recipe.php_version(),
            RuntimeSapi::Embed,
            ThreadModel::Nts,
            self.recipe.target().clone(),
            build_lock.resolved_extensions().clone(),
            RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
            RuntimeArtifactDigests::new(sha256(worker), sha256(&php)).unwrap(),
            RuntimeProvenance::new(build_lock.provider().provider())
                .unwrap()
                .with_provider_version(build_lock.provider().version())
                .unwrap()
                .with_source_digest(prefix.patched_files_sha256())
                .unwrap()
                .with_link_plan_digest(prefix.link_plan_sha256())
                .unwrap(),
        )
        .unwrap();

        let license_export = self.root.path().join("license-export");
        fs::create_dir(&license_export).unwrap();
        fs::write(
            license_export.join("SUMMARY.json"),
            serde_json::to_vec_pretty(&json!({
                "artifacts": {
                    "php-src": {
                        "license": "PHP-3.01",
                        "dumped-at": null
                    }
                },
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
        let licenses = ingest_static_php_cli_licenses(
            &build_lock,
            &metadata,
            &license_export,
            &stage.join("notices"),
        )
        .unwrap();

        fs::write(
            stage.join("ripht-recipe.json"),
            self.recipe.to_json().unwrap(),
        )
        .unwrap();
        fs::write(
            stage.join("ripht-build-lock.json"),
            build_lock.to_json().unwrap(),
        )
        .unwrap();
        fs::write(
            stage.join("ripht-runtime.json"),
            metadata.to_json().unwrap(),
        )
        .unwrap();
        fs::write(
            stage.join("ripht-licenses.json"),
            licenses.to_json().unwrap(),
        )
        .unwrap();

        BuildEvidence {
            build_lock_sha256,
            link_plan_sha256: prefix.link_plan_sha256().to_string(),
        }
    }

    fn platform_inputs(&self) -> StaticPhpCliPlatformInputs {
        if cfg!(target_os = "macos") {
            let compiler_rt = self.root.path().join("libclang_rt.osx.a");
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

    fn write_buildroot(workspace: &Path) {
        let buildroot = workspace.join("buildroot");
        let php = concat!(
            "#!/bin/sh\n",
            "printf '%s' ",
            "'{\"php_version\":\"8.5.12\",\"sapi\":\"cli\",\"zts\":false,",
            "\"extensions\":[\"swoole\",\"Core\",\"date\",\"hash\",\"json\",",
            "\"lexbor\",\"pcre\",\"random\",\"Reflection\",\"SPL\",\"standard\",",
            "\"uri\",\"Zend OPcache\"]}'\n",
        );
        fs::write(buildroot.join("bin/php"), php).unwrap();
        fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();

        let libs = format!("-L{}/lib -lphp -lstdc++", buildroot.display());
        let php_config = format!(
            "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"{libs}\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
            buildroot.display(),
        );
        fs::write(buildroot.join("bin/php-config"), php_config).unwrap();
        fs::set_permissions(
            buildroot.join("bin/php-config"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        fs::write(
            buildroot.join("include/php/main/php_config.h"),
            b"#define HAVE_JIT 1\n#define SW_USE_ASM_CONTEXT 1\n",
        )
        .unwrap();
        fs::write(
            buildroot.join("include/php/main/php_version.h"),
            format!("#define PHP_VERSION \"{PHP_VERSION}\"\n#define PHP_VERSION_ID 80512\n"),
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
}

struct BuildEvidence {
    build_lock_sha256: String,
    link_plan_sha256: String,
}

#[test]
fn complete_runtime_build_is_the_only_generation_that_becomes_current() {
    let fixture = BuildFixture::new();
    let store_root = fixture.root.path().join("runtime-store");
    let store = RuntimeGenerationStore::open(&store_root).unwrap();
    let mut publisher = store.try_publisher(validate_generation).unwrap();
    let stage = publisher.create_stage().unwrap();
    let evidence = fixture.construct_generation(stage.path());

    let staged_bundle = RuntimeBundle::load(stage.path()).unwrap();
    assert_eq!(
        staged_bundle.metadata().build_lock_sha256(),
        evidence.build_lock_sha256,
    );
    assert_eq!(
        staged_bundle.metadata().provenance().link_plan_digest(),
        Some(evidence.link_plan_sha256.as_str()),
    );

    let outcome = publisher
        .publish(stage, RuntimeActivationMode::Initialize)
        .unwrap();
    assert_eq!(
        outcome.disposition,
        RuntimePublicationDisposition::Published
    );
    assert_eq!(
        publisher.current().unwrap().as_ref(),
        Some(&outcome.generation)
    );

    let current = RuntimeBundle::load_current(&store_root).unwrap();
    assert_eq!(current.metadata(), staged_bundle.metadata());
    assert_eq!(
        current.root(),
        store_root
            .join("generations")
            .join(outcome.generation.as_str())
            .canonicalize()
            .unwrap(),
    );

    let interrupted = publisher.create_stage().unwrap();
    let interrupted_path = interrupted.path().to_path_buf();
    fs::write(
        interrupted.path().join("ripht-recipe.json"),
        fixture.recipe.to_json().unwrap(),
    )
    .unwrap();
    drop(interrupted);
    assert!(!interrupted_path.exists());
    assert_eq!(
        publisher.current().unwrap().as_ref(),
        Some(&outcome.generation)
    );

    let tampered = publisher.create_stage().unwrap();
    copy_runtime_tree(current.root(), tampered.path()).unwrap();
    fs::write(
        tampered.path().join("notices/php-src_LICENSE.txt"),
        b"substitute notice\n",
    )
    .unwrap();
    assert!(matches!(
        publisher.publish(tampered, RuntimeActivationMode::ReplaceCurrent),
        Err(RuntimePublicationError::Validation { .. })
    ));
    assert_eq!(
        publisher.current().unwrap().as_ref(),
        Some(&outcome.generation)
    );

    let competing_store = RuntimeGenerationStore::open(&store_root).unwrap();
    assert!(matches!(
        competing_store.try_publisher(validate_generation),
        Err(RuntimePublicationError::Store(
            RuntimePublicationStoreError::PublisherBusy { .. }
        ))
    ));
}

fn validate_generation(path: &Path) -> io::Result<RuntimeGenerationId> {
    RuntimeBundle::load(path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;

    RuntimeGenerationId::parse(hash_tree(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

fn hash_tree(root: &Path) -> io::Result<String> {
    let mut digest = Sha256::new();
    hash_directory(root, root, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_directory(root: &Path, directory: &Path, digest: &mut Sha256) -> io::Result<()> {
    let mut entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("generation contains symlink {}", relative.display()),
            ));
        }

        if metadata.is_dir() {
            digest.update(b"directory\0");
            digest.update(relative.as_os_str().as_encoded_bytes());
            digest.update(b"\0");
            hash_directory(root, &path, digest)?;
        } else if metadata.is_file() {
            let bytes = fs::read(&path)?;
            digest.update(b"file\0");
            digest.update(relative.as_os_str().as_encoded_bytes());
            digest.update(b"\0");
            digest.update([u8::from(metadata.permissions().mode() & 0o111 != 0)]);
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("generation contains special file {}", relative.display()),
            ));
        }
    }

    Ok(())
}

fn copy_runtime_tree(source: &Path, destination: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source_path)?;

        if metadata.is_dir() {
            fs::create_dir(&destination_path)?;
            copy_runtime_tree(&source_path, &destination_path)?;
        } else if metadata.is_file() {
            fs::write(&destination_path, fs::read(&source_path)?)?;
            if metadata.permissions().mode() & 0o111 != 0 {
                fs::set_permissions(&destination_path, fs::Permissions::from_mode(0o755))?;
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot copy {}", source_path.display()),
            ));
        }
    }

    Ok(())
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
        target_environment(),
    ) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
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
