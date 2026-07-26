use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

#[path = "../build_contract.rs"]
mod build_contract;

use build_contract::{
    cargo_plan, docs_rs_enabled, fallback_prefixes, invalid_prefix_message,
    missing_prefix_message, validate_php_prefix, LINK_PLAN, PHP_PREFIX_ENV,
};

#[test]
fn schema_four_plan_resolves_only_the_declared_final_prefix() {
    let prefix = prefix("valid");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    let plan = cargo_plan("macos", "aarch64", &prefix, &plan).expect("plan");
    assert_eq!(plan.archives, vec![PathBuf::from("lib/libphp.a")]);
    let directives = plan.directives;

    assert!(directives
        .iter()
        .any(|directive| directive
            == &format!("rustc-link-arg={}/lib/libphp.a", prefix.display())));
    assert!(directives
        .iter()
        .all(|directive| !directive.contains("/Users/")));
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_four_plan_rejects_target_identity_mismatch() {
    let prefix = prefix("mismatch");
    let plan = write_plan(&prefix, "linux", "x86_64", None);

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_four_plan_rejects_symlinked_archives() {
    let prefix = prefix("symlink");
    let outside = prefix
        .parent()
        .expect("parent")
        .join("outside.a");
    fs::write(&outside, b"outside").expect("outside");
    fs::remove_file(prefix.join("lib/libphp.a")).expect("remove archive");
    std::os::unix::fs::symlink(&outside, prefix.join("lib/libphp.a"))
        .expect("symlink");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
    let _ = fs::remove_file(outside);
}

#[test]
fn schema_four_plan_rejects_tampered_directive_identity() {
    let prefix = prefix("identity");
    let plan = write_plan(&prefix, "macos", "aarch64", Some("0".repeat(64)));

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_four_plan_rejects_tampered_final_prefix_archive() {
    let prefix = prefix("archive-identity");
    let plan = write_plan(&prefix, "macos", "aarch64", None);
    fs::write(prefix.join("lib/libphp.a"), b"tampered")
        .expect("tamper archive");

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_four_plan_rejects_host_linker_paths() {
    let prefix = prefix("host-path");
    let directives =
        vec!["rustc-link-arg=/private/toolchain/libphp.a".to_string()];
    let plan = serde_json::json!({
        "schema_version": 4,
        "target": {"os": "macos", "arch": "aarch64"},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": hash("rustc-link-arg=/private/toolchain/libphp.a\n"),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let plan_path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&plan_path, serde_json::to_vec(&plan).expect("json"))
        .expect("plan");

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan_path).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_four_plan_rejects_undeclared_or_escaped_prefix_archives() {
    let prefix = prefix("archive-operands");
    let plan =
        write_directive_plan(&prefix, "rustc-link-arg={prefix}/lib/unlisted.a");

    assert!(cargo_plan("macos", "aarch64", &prefix, &plan).is_err());
    let escaped = write_directive_plan(
        &prefix,
        "rustc-link-arg={prefix}escape/lib/libphp.a",
    );
    assert!(cargo_plan("macos", "aarch64", &prefix, &escaped).is_err());
    let by_name = write_directive_plan(&prefix, "rustc-link-arg=-lunlisted");
    assert!(cargo_plan("macos", "aarch64", &prefix, &by_name).is_err());
    let static_by_name =
        write_directive_plan(&prefix, "rustc-link-lib=static=unlisted");
    assert!(cargo_plan("macos", "aarch64", &prefix, &static_by_name).is_err());
    let bare_by_name = write_directive_plan(&prefix, "rustc-link-lib=unlisted");
    assert!(cargo_plan("macos", "aarch64", &prefix, &bare_by_name).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn prefix_validation_requires_non_symlink_static_libphp() {
    let prefix = prefix("validation");
    assert!(validate_php_prefix(&prefix));
    assert!(invalid_prefix_message(&prefix).contains(PHP_PREFIX_ENV));
    assert_eq!(LINK_PLAN, "consumer-link-plan.json");
    assert!(docs_rs_enabled(Some("1")));
    assert!(missing_prefix_message().contains(LINK_PLAN));
    assert_eq!(
        fallback_prefixes("/tmp/ripht")[0],
        PathBuf::from("/tmp/ripht/.ripht/php")
    );
    let _ = fs::remove_dir_all(prefix);
}

fn prefix(name: &str) -> PathBuf {
    let prefix = std::env::temp_dir().join(format!(
        "ripht-build-contract-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&prefix);
    fs::create_dir_all(prefix.join("lib")).expect("lib");
    fs::write(prefix.join("lib/libphp.a"), b"php").expect("archive");
    prefix
}

fn write_plan(
    prefix: &Path,
    os: &str,
    arch: &str,
    identity: Option<String>,
) -> PathBuf {
    let directives = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
    ];
    let directive_hash = identity
        .unwrap_or_else(|| hash(format!("{}\n", directives.join("\n"))));
    let plan = serde_json::json!({
        "schema_version": 4,
        "target": {"os": os, "arch": arch},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": directive_hash,
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn write_directive_plan(prefix: &Path, directive: &str) -> PathBuf {
    let plan = serde_json::json!({
        "schema_version": 4,
        "target": {"os": "macos", "arch": "aarch64"},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": [directive],
        "directives_sha256": hash(format!("{directive}\n")),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn hash(value: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(value.as_ref()))
}
