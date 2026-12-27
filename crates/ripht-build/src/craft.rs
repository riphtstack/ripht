//! Importing a `static-php-cli` `craft.yml` file into a [`RuntimeRecipe`].
//!
//! When building PHP with your own extensions (`ripht build craft.yml --spc
//! /path/to/static-php-cli --use`), Ripht parses `craft.yml`, checks that the
//! PHP version meets its branch's security floor, rejects unsupported SAPIs
//! (such as `fpm`) or thread-safe builds, and automatically adds whichever of
//! `cli` and `embed` the craft file left out.

use ripht_runtime_manifest::{ExtensionInputs, ExtensionResolutionError, RuntimeTargetTriple};
use serde::Deserialize;
use thiserror::Error;

use crate::{BuildSapi, PackageSourcePolicy, RuntimeRecipe, RuntimeRecipeError};

/// Parses a `static-php-cli` `craft.yml` file into a validated [`RuntimeRecipe`].
///
/// Ripht always needs both the `cli` and `embed` SAPIs, so any missing one is
/// added automatically and reported in [`ImportedCraft::added_sapis`]. Unknown
/// YAML keys, unsupported SAPIs (such as `fpm` or `micro`), or disabled
/// `clean-build` / `craft-options.doctor` / `craft-options.download` settings
/// are rejected.
///
/// # Example
///
/// ```rust
/// use ripht_build::{BuildSapi, import_static_php_cli_craft};
/// use ripht_runtime_manifest::RuntimeTargetTriple;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let craft_yml = "php-version: 8.5.14\nextensions: mbstring, curl\nsapi: [embed]\n";
/// let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
/// let imported = import_static_php_cli_craft(craft_yml, target)?;
///
/// assert_eq!(imported.recipe.php_version(), "8.5.14");
/// assert_eq!(imported.added_sapis, vec![BuildSapi::Cli]);
/// assert_eq!(imported.recipe.sapis(), [BuildSapi::Cli, BuildSapi::Embed]);
/// # Ok(())
/// # }
/// ```
pub fn import_static_php_cli_craft(
    input: &str,
    target: RuntimeTargetTriple,
) -> Result<ImportedCraft, CraftImportError> {
    let craft: Craft = serde_saphyr::from_str(input)?;
    let extensions = ExtensionInputs {
        explicit_additions: craft.extensions.names(),
        ..ExtensionInputs::default()
    }
    .resolve()?;

    let mut builder = RuntimeRecipe::builder(craft.php_version, target, extensions);
    for package in craft.packages.names() {
        builder = builder.package(package);
    }
    if let Some(path) = craft.build_options.with_config_file_path {
        builder = builder.configuration_file_path(path)?;
    }
    if let Some(path) = craft.build_options.with_config_file_scan_dir {
        builder = builder.configuration_scan_directory(path)?;
    }
    if craft.download_options.prefer_binary {
        builder = builder.package_source_policy(PackageSourcePolicy::PreferBinary);
    }

    for (field, supported) in [
        ("clean-build", craft.clean_build),
        ("craft-options.doctor", craft.craft_options.doctor),
        ("craft-options.download", craft.craft_options.download),
    ] {
        if !supported {
            return Err(CraftImportError::UnsupportedSetting { field });
        }
    }

    let mut requested = Vec::new();
    for name in craft.sapi.names() {
        let sapi = match name.as_str() {
            "cli" => BuildSapi::Cli,
            "embed" => BuildSapi::Embed,
            _ => return Err(CraftImportError::UnsupportedSapi { name }),
        };
        requested.push(sapi);
    }
    let mut added_sapis = Vec::new();
    for sapi in [BuildSapi::Cli, BuildSapi::Embed] {
        if !requested.contains(&sapi) {
            added_sapis.push(sapi);
        }
        builder = builder.sapi(sapi);
    }

    Ok(ImportedCraft {
        recipe: builder.build()?,
        added_sapis,
    })
}

/// Result of importing a `static-php-cli` `craft.yml` file.
#[derive(Debug)]
pub struct ImportedCraft {
    /// Validated recipe ready to drive a static PHP build.
    pub recipe: RuntimeRecipe,
    /// Required SAPIs (`cli` and/or `embed`) that the `craft.yml` omitted and
    /// Ripht added automatically.
    pub added_sapis: Vec<BuildSapi>,
}

/// Errors returned when a `craft.yml` file cannot be imported as a Ripht build.
#[derive(Debug, Error)]
pub enum CraftImportError {
    /// The YAML could not be parsed or contains a field Ripht does not support
    /// (for example `enable-zts` or `extra-env`).
    #[error(transparent)]
    Yaml(#[from] serde_saphyr::Error),
    /// An extension name in the craft file is invalid.
    #[error(transparent)]
    Extensions(#[from] ExtensionResolutionError),
    /// The resulting recipe failed validation (for example, an unpatched PHP release).
    #[error(transparent)]
    Recipe(#[from] RuntimeRecipeError),
    /// The craft file requested a SAPI other than `cli` or `embed`.
    #[error("Ripht only builds cli and embed. Remove '{name}' from sapi.")]
    UnsupportedSapi {
        /// Unsupported SAPI name from the craft file.
        name: String,
    },
    /// A craft setting was disabled that Ripht requires to be enabled.
    #[error("Set {field} to true or remove it.")]
    UnsupportedSetting {
        /// YAML field path in the craft file.
        field: &'static str,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Craft {
    php_version: String,
    #[serde(default)]
    extensions: Names,
    #[serde(default)]
    packages: Names,
    #[serde(default)]
    sapi: Names,
    #[serde(default = "enabled")]
    clean_build: bool,
    #[serde(default)]
    build_options: BuildOptions,
    #[serde(default)]
    download_options: DownloadOptions,
    #[serde(default)]
    craft_options: CraftOptions,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Names {
    List(Vec<String>),
    CommaSeparated(String),
}

impl Default for Names {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

impl Names {
    fn names(self) -> Vec<String> {
        match self {
            Self::List(names) => names,
            Self::CommaSeparated(names) if names.trim().is_empty() => Vec::new(),
            Self::CommaSeparated(names) => names
                .split(',')
                .map(|name| name.trim().to_owned())
                .collect(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct BuildOptions {
    with_config_file_path: Option<String>,
    with_config_file_scan_dir: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct DownloadOptions {
    prefer_binary: bool,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CraftOptions {
    doctor: bool,
    download: bool,
}

impl Default for CraftOptions {
    fn default() -> Self {
        Self {
            doctor: true,
            download: true,
        }
    }
}

fn enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import(input: &str) -> Result<ImportedCraft, CraftImportError> {
        import_static_php_cli_craft(
            input,
            RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        )
    }

    #[test]
    fn imports_craft_settings_and_adds_the_required_sapi() {
        let craft = import(
            r#"
php-version: 8.5.14
extensions: mbstring, curl
packages: [libwebp]
sapi: [embed]
build-options:
  with-config-file-path: /etc/ripht/php
download-options:
  prefer-binary: true
"#,
        )
        .unwrap();
        assert_eq!(craft.recipe.php_version(), "8.5.14");
        assert_eq!(craft.added_sapis, [BuildSapi::Cli]);
        assert_eq!(craft.recipe.sapis(), [BuildSapi::Cli, BuildSapi::Embed]);
        assert_eq!(craft.recipe.packages(), ["libwebp"]);
        assert_eq!(
            craft.recipe.package_source_policy(),
            PackageSourcePolicy::PreferBinary
        );
        assert_eq!(
            craft.recipe.php_configuration().file_path(),
            Some("/etc/ripht/php")
        );
        let extensions: Vec<_> = craft
            .recipe
            .extensions()
            .iter()
            .map(|extension| extension.name().as_str())
            .collect();
        assert_eq!(extensions, ["curl", "mbstring"]);
    }

    #[test]
    fn refuses_unknown_settings_by_name() {
        for (setting, name) in [
            ("extra-env: {}", "extra-env"),
            ("build-options: {enable-zts: true}", "enable-zts"),
            ("download-options: {custom-url: []}", "custom-url"),
            ("craft-options: {build: false}", "build"),
            ("sapi: [fpm]", "fpm"),
            ("craft-options: {download: false}", "craft-options.download"),
        ] {
            let error = import(&format!("php-version: 8.5.14\n{setting}")).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
        assert!(import("php-version: 8.5.1").is_err());
    }

    #[test]
    fn skips_build_options_for_php_defaults() {
        let imported = import("php-version: 8.5.14\nextensions: [iconv]").unwrap();
        let stage = tempfile::tempdir().unwrap();
        let manifest = crate::render_static_php_cli_craft(
            &imported.recipe,
            &std::collections::BTreeMap::new(),
            stage.path(),
        )
        .unwrap();
        assert!(!manifest.contains("build-options:"));
    }
}
