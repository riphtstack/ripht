use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;

use ripht_host::{
    ExtensionInputs, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeBundle, RuntimeBundleError,
    RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTarget, ThreadModel,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn metadata(link_plan_digest: &str) -> RuntimeProfileMetadata {
    RuntimeProfileMetadata::new(
        "sha256:runtime",
        "8.5.0",
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        RuntimeTarget::new(std::env::consts::OS, std::env::consts::ARCH).unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
        RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
        RuntimeArtifactDigests::new(
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
            "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb",
        )
        .unwrap(),
        RuntimeProvenance::new("test")
            .unwrap()
            .with_link_plan_digest(link_plan_digest)
            .unwrap(),
    )
    .unwrap()
}

fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn link_directives() -> Vec<String> {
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

fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

fn static_php_archive() -> Vec<u8> {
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

fn write_bundle(root: &Path) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // From the contract, not restated. See the `ripht-cli` package fixture for
    // the same note.
    for header in ripht_runtime_manifest::REQUIRED_PHP_HEADERS {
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
    let directives = link_directives();
    fs::write(
        root.join("prefix/lib/ripht-link-plan.json"),
        serde_json::json!({
            "schema_version": 5,
            "target": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "env": target_env()
            },
            "archives": [{
                "path": "lib/libphp.a",
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!(
        "{:x}",
        Sha256::digest(fs::read(root.join("prefix/lib/ripht-link-plan.json")).unwrap())
    );
    fs::write(root.join("worker"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(root.join("php"), b"#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [root.join("worker"), root.join("php")] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
    fs::write(
        root.join("ripht-runtime.json"),
        metadata(&link_plan_digest).to_json().unwrap(),
    )
    .unwrap();
}

#[test]
fn loads_and_validates_a_generation() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    let bundle = RuntimeBundle::load(temp.path()).unwrap();

    assert_eq!(bundle.metadata().php_version(), "8.5.0");
    assert_eq!(bundle.metadata().provenance().provider(), "test");
    assert_eq!(bundle.php_executable(), bundle.root().join("php"));
}

#[test]
fn accepts_the_legacy_php_include_layout() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::create_dir_all(temp.path().join("prefix/include")).unwrap();
    fs::rename(
        temp.path().join("prefix/include/php"),
        temp.path().join("prefix/php"),
    )
    .unwrap();

    assert!(RuntimeBundle::load(temp.path()).is_ok());
}

#[test]
fn current_must_be_a_relative_in_store_link() {
    let temp = tempdir().unwrap();
    let generation = temp.path().join("generations/abc");
    write_bundle(&generation);
    #[cfg(unix)]
    std::os::unix::fs::symlink("generations/abc", temp.path().join("current")).unwrap();

    #[cfg(unix)]
    assert!(RuntimeBundle::load_current(temp.path()).is_ok());
}

#[test]
fn incomplete_static_prefix_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/libphp.a")).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::Io { .. })
    ));
}

#[test]
fn invalid_link_plan_is_rejected_after_artifact_shape_validation() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::write(
        temp.path().join("prefix/lib/ripht-link-plan.json"),
        r#"{"schema_version":3}"#,
    )
    .unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::DigestMismatch {
            label: "link plan",
            ..
        })
    ));
}

/// macOS may derive a plan from `php-config` when none is staged.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_without_a_link_plan_is_accepted() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    // Remove the plan and the digest that attests to it. Neither is a claim
    // anyone is making any more.
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    // A prefix with neither carries no directives and no way to derive them,
    // which is a different generation entirely. `php-config` is what makes the
    // plan optional rather than absent.
    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        temp.path().join("prefix/lib/libclang_rt.osx.a"),
        b"builtins",
    )
    .unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    RuntimeBundle::load(temp.path()).expect("a generation with no staged link plan must load");
}

/// Prefix admission must run the complete macOS derivation before a worker can
/// inherit a generation that will fail during its own SAPI build.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_with_an_unusable_derived_plan_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::InvalidLinkPlan { detail, .. })
            if detail.contains("RIPHT_LINK_PLAN_REQUIRED")
                && detail.contains("exactly one is required")
    ));
}

/// A planless generation must not execute configuration outside its immutable
/// root while deciding whether its prefix is usable.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_generation_rejects_an_escaping_php_config_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let generation = tempdir().unwrap();
    write_bundle(generation.path());
    fs::remove_file(generation.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let outside = tempdir().unwrap();
    let outside_php_config = outside.path().join("php-config");
    fs::write(&outside_php_config, "#!/bin/sh\necho '-lz'\n").unwrap();
    fs::set_permissions(&outside_php_config, fs::Permissions::from_mode(0o755)).unwrap();
    let php_config = generation.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    symlink(outside_php_config, &php_config).unwrap();

    let metadata_path = generation.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    assert!(matches!(
        RuntimeBundle::load(generation.path()),
        Err(RuntimeBundleError::SymlinkArtifact {
            label: "php-config",
            path,
        }) if path.ends_with("prefix/bin/php-config")
    ));
}

/// Linux must refuse the same php-config-only bundle before a worker exists.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_generation_without_a_link_plan_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    let php_config = temp.path().join("prefix/bin/php-config");
    fs::create_dir_all(php_config.parent().unwrap()).unwrap();
    fs::write(&php_config, "#!/bin/sh\nexit 0\n").unwrap();
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::InvalidLinkPlan { detail, .. })
            if detail.contains("RIPHT_LINK_PLAN_REQUIRED")
    ));
}

/// A staged plan with no digest behind it is still refused.
///
/// The requirement narrowed rather than vanished: an attestation offered is an
/// attestation honoured, and a file present with nothing vouching for it is a
/// half-made claim.
#[test]
fn missing_link_plan_digest_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let metadata_path = temp.path().join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = serde_json::Value::Null;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::MissingLinkPlanDigest)
    ));
}

#[test]
fn link_plan_digest_without_a_staged_plan_is_rejected() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    fs::remove_file(temp.path().join("prefix/lib/ripht-link-plan.json")).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::UnexpectedLinkPlanDigest)
    ));
}

#[cfg(unix)]
#[test]
fn non_executable_php_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let php = temp.path().join("php");
    let mut permissions = fs::metadata(&php).unwrap().permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&php, permissions).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::NotExecutable(path)) if path.ends_with("php")
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_php_executable_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside-php");
    fs::rename(temp.path().join("php"), &outside).unwrap();
    symlink(&outside, temp.path().join("php")).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::SymlinkArtifact {
            label: "artifact",
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_required_artifact_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside.a");
    fs::write(&outside, b"outside").unwrap();
    fs::remove_file(temp.path().join("prefix/lib/libphp.a")).unwrap();
    symlink(&outside, temp.path().join("prefix/lib/libphp.a")).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::SymlinkArtifact { .. })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_required_directory_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let include = temp.path().join("prefix/include");
    let outside = temp.path().join("outside-include");
    fs::rename(&include, &outside).unwrap();
    symlink(&outside, &include).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::SymlinkArtifact { .. })
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_runtime_metadata_is_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    write_bundle(temp.path());
    let outside = temp.path().join("outside-runtime.json");
    fs::rename(temp.path().join("ripht-runtime.json"), &outside).unwrap();
    symlink(&outside, temp.path().join("ripht-runtime.json")).unwrap();

    assert!(matches!(
        RuntimeBundle::load(temp.path()),
        Err(RuntimeBundleError::SymlinkArtifact { .. })
    ));
}

/// Every worker is told it is a worker, whoever built the generation.
///
/// Workers spawn with a cleared environment, so this variable is the only
/// signal a re-executed binary has that it was started to serve rather than to
/// run a command line. Gating it on which provider built the generation made
/// that signal a property of the builder, which it is not.
#[test]
fn a_spawned_worker_is_told_it_is_a_worker() {
    let temp = tempdir().unwrap();
    write_bundle(temp.path());

    let bundle = RuntimeBundle::load(temp.path()).expect("bundle loads");
    let command = bundle.worker_command(temp.path()).expect("worker command");

    assert_eq!(
        command
            .environment()
            .get(OsStr::new(ripht_php_worker::WORKER_ENV))
            .map(OsString::as_os_str),
        Some(OsStr::new(ripht_php_worker::WORKER_TOKEN))
    );
}
