#![cfg(all(unix, feature = "cli"))]

use std::process::Command;

use ripht_build::{BuildSapi, RuntimeRecipe};
use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};
use tempfile::tempdir;

mod support;

use support::with_source;

fn recipe(version: &str) -> String {
    RuntimeRecipe::builder(
        version,
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap()
    .to_json()
    .unwrap()
}

#[test]
fn craft_prints_the_manifest_for_a_patched_recipe() {
    let root = tempdir().unwrap();
    let path = root.path().join("recipe.json");
    std::fs::write(&path, recipe("8.5.14")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht-prefix"))
        .args(["craft", "--recipe"])
        .arg(&path)
        .arg("--staging")
        .arg(root.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let craft = String::from_utf8(output.stdout).unwrap();
    assert!(craft.starts_with("php-version: \"8.5.14\"\n"), "{craft}");
}

#[test]
fn an_unpatched_recipe_is_refused_naming_the_floor() {
    let root = tempdir().unwrap();
    let path = root.path().join("recipe.json");
    let json = recipe("8.5.14").replace("\"8.5.14\"", "\"8.5.10\"");
    std::fs::write(&path, json).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ripht-prefix"))
        .args(["craft", "--recipe"])
        .arg(&path)
        .arg("--staging")
        .arg(root.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("RIPHT_PHP_SECURITY_FLOOR"), "{stderr}");
}

#[test]
fn craft_stages_a_source_given_as_name_and_path() {
    use sha2::{Digest, Sha256};

    let root = tempdir().unwrap();
    let archive = root.path().join("igbinary.tar.gz");
    std::fs::write(&archive, b"igbinary").unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    let json = with_source(
        &recipe,
        "ext-igbinary",
        "https://example.com/igbinary.tar.gz",
        &format!("{:x}", Sha256::digest(b"igbinary")),
    )
    .to_json()
    .unwrap();
    let recipe = root.path().join("recipe.json");
    std::fs::write(&recipe, json).unwrap();
    let staging = root.path().join("staging");
    std::fs::create_dir(&staging).unwrap();

    let craft = |source: &str| {
        Command::new(env!("CARGO_BIN_EXE_ripht-prefix"))
            .args(["craft", "--recipe"])
            .arg(&recipe)
            .arg("--staging")
            .arg(&staging)
            .args(["--source", source])
            .output()
            .unwrap()
    };

    let output = craft(&format!("ext-igbinary={}", archive.display()));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("ext-igbinary:file://")
    );

    for malformed in ["ext-igbinary", "=path", "ext-igbinary="] {
        let output = craft(malformed);
        assert!(!output.status.success(), "{malformed}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("expected NAME=PATH"),
            "{malformed}"
        );
    }
}

fn stage(target: &str, sdk: Option<&std::path::Path>) -> (bool, String) {
    let root = tempdir().unwrap();
    let json = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new(target).unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap()
    .to_json()
    .unwrap();
    let recipe = root.path().join("recipe.json");
    std::fs::write(&recipe, json).unwrap();
    let compiler = root.path().join("cc");
    std::fs::write(&compiler, b"#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_ripht-prefix"));
    command
        .args(["stage", "--recipe"])
        .arg(&recipe)
        .arg("--workspace")
        .arg(root.path().join("no-such-workspace"))
        .args(["--provider-version", "3.0.0-alpha1"])
        .args(["--provider-source-commit", &"a".repeat(40)])
        .args(["--provider-source-sha256", &"e".repeat(64)])
        .arg("--compiler")
        .arg(&compiler)
        .arg("--out")
        .arg(root.path().join("prefix"));
    if let Some(sdk) = sdk {
        command.arg("--sdk").arg(sdk);
    }
    let output = command.output().unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn stage_checks_its_platform_arguments_before_reading_the_workspace() {
    let sdk = tempdir().unwrap();

    let (ok, stderr) = stage("aarch64-apple-darwin", None);
    assert!(
        !ok && stderr.contains("a macOS prefix needs --sdk"),
        "{stderr}"
    );
    let (ok, stderr) = stage("x86_64-unknown-linux-gnu", Some(sdk.path()));
    assert!(
        !ok && stderr.contains("--sdk applies to macOS prefixes only"),
        "{stderr}"
    );

    for (target, sdk) in [
        ("aarch64-apple-darwin", Some(sdk.path())),
        ("x86_64-unknown-linux-gnu", None),
    ] {
        let (ok, stderr) = stage(target, sdk);
        assert!(!ok, "{target}");
        assert!(stderr.contains("no-such-workspace"), "{target}: {stderr}");
    }
}
