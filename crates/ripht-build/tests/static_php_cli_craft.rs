#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use ripht_build::{BuildSapi, ProviderPlanError, RuntimeRecipe, render_static_php_cli_craft};
use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn builder() -> ripht_build::RuntimeRecipeBuilder {
    RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Embed)
}

#[test]
fn a_recipe_without_overrides_renders_its_pinned_release() {
    let staging = tempdir().unwrap();
    let craft = render_static_php_cli_craft(
        &builder().build().unwrap(),
        &BTreeMap::new(),
        staging.path(),
    )
    .unwrap();

    assert!(craft.starts_with("php-version: \"8.5.14\"\n"), "{craft}");
    assert!(craft.contains("sapi:\n  - \"embed\"\n"), "{craft}");
    assert!(!craft.contains("custom-url"), "{craft}");
    assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 0);
}

#[test]
fn an_override_is_staged_verified_and_named_by_its_staged_path() {
    let sources = tempdir().unwrap();
    let archive = sources.path().join("igbinary.tar.gz");
    fs::write(&archive, b"igbinary source").unwrap();
    let digest = format!("{:x}", Sha256::digest(b"igbinary source"));
    let recipe = builder()
        .source_override(
            "igbinary",
            "https://codeload.github.com/igbinary/igbinary/tar.gz/abc.tar.gz",
            digest,
        )
        .unwrap()
        .build()
        .unwrap();
    let staging = tempdir().unwrap();
    let archives = BTreeMap::from([("igbinary".to_string(), archive.clone())]);

    let craft = render_static_php_cli_craft(&recipe, &archives, staging.path()).unwrap();
    let staged = fs::canonicalize(staging.path())
        .unwrap()
        .join("igbinary.tar.gz");
    assert_eq!(fs::read(&staged).unwrap(), b"igbinary source");
    assert!(
        craft.contains(&format!(
            "  custom-url:\n    - \"igbinary:file://{}\"",
            staged.display()
        )),
        "{craft}"
    );

    fs::write(&archive, b"tampered").unwrap();
    let again = tempdir().unwrap();
    assert!(matches!(
        render_static_php_cli_craft(&recipe, &archives, again.path()),
        Err(ProviderPlanError::SourceArchiveDigestMismatch { .. })
    ));
    assert!(matches!(
        render_static_php_cli_craft(&recipe, &BTreeMap::new(), again.path()),
        Err(ProviderPlanError::MissingSourceArchive { .. })
    ));
    let stray = BTreeMap::from([
        ("igbinary".to_string(), archive),
        ("redis".to_string(), PathBuf::from("/nonexistent")),
    ]);
    assert!(matches!(
        render_static_php_cli_craft(&recipe, &stray, again.path()),
        Err(ProviderPlanError::UnexpectedSourceArchive { .. })
    ));
}
