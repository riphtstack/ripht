#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use ripht_build::{BuildSapi, PackageSourcePolicy, RuntimeRecipe, static_php_cli};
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
    let craft = static_php_cli::render_craft(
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
fn a_recipe_renders_every_section_with_quoted_values() {
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs {
            baseline: vec!["igbinary".into(), "opcache".into()],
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
    .unwrap();
    let staging = tempdir().unwrap();

    assert_eq!(
        static_php_cli::render_craft(&recipe, &BTreeMap::new(), staging.path()).unwrap(),
        concat!(
            "php-version: \"8.5.14\"\n",
            "clean-build: true\n",
            "extensions:\n",
            "  - \"curl\"\n",
            "  - \"igbinary\"\n",
            "  - \"opcache\"\n",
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
}

#[test]
fn an_override_needs_an_archive_suffix_static_php_cli_reads() {
    let sources = tempdir().unwrap();
    let archive = sources.path().join("openssl.source");
    fs::write(&archive, b"openssl source").unwrap();
    let recipe = builder()
        .source_override(
            "openssl",
            "https://example.com/openssl.source",
            format!("{:x}", Sha256::digest(b"openssl source")),
        )
        .unwrap()
        .build()
        .unwrap();
    let staging = tempdir().unwrap();

    assert!(matches!(
        static_php_cli::render_craft(
            &recipe,
            &BTreeMap::from([("openssl".to_string(), archive)]),
            staging.path(),
        ),
        Err(static_php_cli::CraftRenderError::UnsupportedSourceArchiveFormat { .. })
    ));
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

    let craft = static_php_cli::render_craft(&recipe, &archives, staging.path()).unwrap();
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
        static_php_cli::render_craft(&recipe, &archives, again.path()),
        Err(static_php_cli::CraftRenderError::SourceArchiveDigestMismatch { .. })
    ));
    assert!(matches!(
        static_php_cli::render_craft(&recipe, &BTreeMap::new(), again.path()),
        Err(static_php_cli::CraftRenderError::MissingSourceArchive { .. })
    ));
    let stray = BTreeMap::from([
        ("igbinary".to_string(), archive),
        ("redis".to_string(), PathBuf::from("/nonexistent")),
    ]);
    assert!(matches!(
        static_php_cli::render_craft(&recipe, &stray, again.path()),
        Err(static_php_cli::CraftRenderError::UnexpectedSourceArchive { .. })
    ));
}
