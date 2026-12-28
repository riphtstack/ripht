//! A generation that `ripht-build` assembles, opened as a host's PHP build.

#![cfg(all(unix, any(target_os = "linux", target_os = "macos")))]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use ripht_build::{
    BuildActivationMode, BuildSapi, BuildStore, BuildStoreError, BuildTree, PackageSourcePolicy,
    RuntimeRecipe, StaticPhpCliPlatformInputs, materialize_static_php_cli_prefix,
    read_static_php_cli_output, source_build_lock,
};
use ripht_host::PhpBuild;
use ripht_runtime_manifest::{
    ExtensionInputs, ProviderPin, REQUIRED_PHP_HEADERS, RuntimeTargetTriple,
};
use serde_json::json;
use sha2::{Digest, Sha256};

mod support;

use support::tempdir;

const PHP_VERSION: &str = "8.5.14";
const PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";

#[test]
fn an_assembled_generation_opens_as_the_current_build() {
    let root = tempdir().unwrap();
    let artifact = root.path().join("artifact");
    let worker = root.path().join("worker");
    let scratch = root.path().join("scratch");
    let store_root = root.path().join("runtime-store");
    fs::create_dir(&scratch).unwrap();
    stage_artifact(root.path(), &artifact);
    write_executable(&worker, probe_script(&["ripht"]).as_bytes());
    let store =
        BuildStore::open(&store_root, |path: &Path| PhpBuild::open(path).map(|_| ())).unwrap();

    let tree = BuildTree::from_prefix_artifact(&artifact, &worker, &scratch).unwrap();
    let staged = PhpBuild::open(tree.path()).unwrap();
    assert_eq!(
        staged.metadata().build_lock_sha256(),
        tree.build_lock_sha256()
    );
    let installed = store
        .install_and_activate(tree.path(), BuildActivationMode::Initialize)
        .unwrap()
        .build_id;

    let current = PhpBuild::current(&store_root).unwrap();
    assert_eq!(current.metadata(), staged.metadata());
    assert_eq!(
        current.root(),
        store.build_path(&installed).canonicalize().unwrap()
    );

    fs::write(
        tree.path().join("notices/php-src_LICENSE.txt"),
        b"substitute notice\n",
    )
    .unwrap();
    assert!(matches!(
        store.install_and_activate(tree.path(), BuildActivationMode::ReplaceCurrent),
        Err(BuildStoreError::Validation { .. })
    ));
    assert_eq!(
        PhpBuild::current(&store_root).unwrap().root(),
        current.root()
    );
}

/// Stages a fixture provider run into `artifact` the way `ripht-prefix stage`
/// lays it out.
fn stage_artifact(root: &Path, artifact: &Path) {
    let workspace = root.join("workspace");
    for directory in [
        workspace.join("buildroot/bin"),
        workspace.join("buildroot/lib"),
        workspace.join("buildroot/include/php/main"),
        workspace.join("downloads"),
        workspace.join("source/php-src/main"),
        artifact.join("provider-licenses"),
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    write_provider_output(&workspace);
    write_buildroot(&workspace);

    let target = RuntimeTargetTriple::new(runtime_target()).unwrap();
    let extensions = ExtensionInputs {
        baseline: vec!["igbinary".to_string()],
        ..ExtensionInputs::new()
    }
    .resolve()
    .unwrap();
    let recipe = RuntimeRecipe::builder(PHP_VERSION, target.clone(), extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()
        .unwrap();
    let provider =
        ProviderPin::new("static-php-cli", PROVIDER_VERSION, target, "e".repeat(64)).unwrap();
    let output = read_static_php_cli_output(&recipe, &workspace).unwrap();
    let build_lock = source_build_lock(&recipe, output, provider).unwrap();
    let prefix = materialize_static_php_cli_prefix(
        &recipe,
        &build_lock,
        &workspace,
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
            "identity": prefix.identity(),
            "build_lock": build_lock,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        artifact.join("provider-licenses/SUMMARY.json"),
        serde_json::to_vec(&json!({
            "artifacts": {"php-src": {"license": "PHP-3.01", "dumped-at": null}},
            "summary": {}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        artifact.join("provider-licenses/php-src_LICENSE.txt"),
        b"PHP License 3.01 fixture\n",
    )
    .unwrap();
}

/// A PHP or worker stand-in that reports a PHP loading igbinary, `modules` and
/// the core extensions.
fn probe_script(modules: &[&str]) -> String {
    let core = [
        "igbinary",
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
    let extensions = [&core[..], modules].concat();
    let profile = json!({
        "php_version": PHP_VERSION,
        "sapi": "cli",
        "zts": false,
        "extensions": extensions,
    });

    format!("#!/bin/sh\nprintf '%s' '{profile}'\n")
}

fn platform_inputs(root: &Path) -> StaticPhpCliPlatformInputs {
    if cfg!(target_os = "macos") {
        let compiler_rt = root.join("libclang_rt.osx.a");
        write_archive(&compiler_rt, &["builtins.o"]);

        StaticPhpCliPlatformInputs::MacOs {
            compiler_sha256: "a".repeat(64),
            sdk_sha256: "b".repeat(64),
            compiler_rt_sha256: format!("{:x}", Sha256::digest(fs::read(&compiler_rt).unwrap())),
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
    write_executable(&buildroot.join("bin/php"), probe_script(&[]).as_bytes());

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
        format!("#define PHP_VERSION \"{PHP_VERSION}\"\n#define PHP_VERSION_ID 80514\n"),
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
