//! Importing and rendering `static-php-cli` `craft.yml` files for [`RuntimeRecipe`].
//!
//! When building PHP with your own extensions (`ripht build craft.yml --spc
//! /path/to/static-php-cli --use`), Ripht parses `craft.yml`, checks that the
//! PHP version meets its branch's security floor, rejects unsupported SAPIs
//! (such as `fpm`) or thread-safe builds, and automatically adds whichever of
//! `cli` and `embed` the craft file left out.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(feature = "custom-build")]
use ripht_runtime_manifest::{ExtensionInputs, ExtensionResolutionError, RuntimeTargetTriple};
#[cfg(feature = "custom-build")]
use serde::Deserialize;
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(feature = "custom-build")]
use thiserror::Error;

#[cfg(feature = "custom-build")]
use crate::RuntimeRecipeError;
use crate::{BuildSapi, PackageSourcePolicy, RuntimeRecipe};

#[cfg(feature = "custom-build")]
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
/// use ripht_build::{BuildSapi, static_php_cli::import_craft};
/// use ripht_runtime_manifest::RuntimeTargetTriple;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let craft_yml = "php-version: 8.5.14\nextensions: mbstring, curl\nsapi: [embed]\n";
/// let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
/// let imported = import_craft(craft_yml, target)?;
///
/// assert_eq!(imported.recipe.php_version(), "8.5.14");
/// assert_eq!(imported.added_sapis, vec![BuildSapi::Cli]);
/// assert_eq!(imported.recipe.sapis(), [BuildSapi::Cli, BuildSapi::Embed]);
/// # Ok(())
/// # }
/// ```
pub fn import_craft(
    input: &str,
    target: RuntimeTargetTriple,
) -> Result<ImportedCraft, CraftImportError> {
    let craft: Craft = serde_saphyr::from_str(input)?;
    let names = craft.extensions.names();

    // static-php-cli builds names such as `password-argon2` into another
    // extension, so PHP never reports them as loaded.
    if let Some(name) = names
        .iter()
        .find(|name| name.contains('-') && !name.starts_with("ext-"))
    {
        return Err(CraftImportError::UnsupportedExtension { name: name.clone() });
    }

    let extensions = ExtensionInputs {
        explicit_additions: names,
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

#[cfg(feature = "custom-build")]
/// Result of importing a `static-php-cli` `craft.yml` file.
#[derive(Debug)]
pub struct ImportedCraft {
    /// Validated recipe ready to drive a static PHP build.
    pub recipe: RuntimeRecipe,
    /// Required SAPIs (`cli` and/or `embed`) that the `craft.yml` omitted and
    /// Ripht added automatically.
    pub added_sapis: Vec<BuildSapi>,
}

#[cfg(feature = "custom-build")]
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
    /// The craft file requested an extension Ripht cannot build.
    #[error("Ripht can't build the extension '{name}'. Remove it from extensions.")]
    UnsupportedExtension {
        /// Unsupported extension name from the craft file.
        name: String,
    },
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

#[cfg(feature = "custom-build")]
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

#[cfg(feature = "custom-build")]
#[derive(Deserialize)]
#[serde(untagged)]
enum Names {
    List(Vec<String>),
    CommaSeparated(String),
}

#[cfg(feature = "custom-build")]
impl Default for Names {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

#[cfg(feature = "custom-build")]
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

#[cfg(feature = "custom-build")]
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct BuildOptions {
    with_config_file_path: Option<String>,
    with_config_file_scan_dir: Option<String>,
}

#[cfg(feature = "custom-build")]
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct DownloadOptions {
    prefer_binary: bool,
}

#[cfg(feature = "custom-build")]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CraftOptions {
    doctor: bool,
    download: bool,
}

#[cfg(feature = "custom-build")]
impl Default for CraftOptions {
    fn default() -> Self {
        Self {
            doctor: true,
            download: true,
        }
    }
}

#[cfg(feature = "custom-build")]
fn enabled() -> bool {
    true
}

#[cfg(all(test, feature = "custom-build"))]
mod tests {
    use super::*;

    fn import(input: &str) -> Result<ImportedCraft, CraftImportError> {
        import_craft(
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
        let error = import("php-version: 8.5.1").unwrap_err();
        assert!(error.to_string().contains("8.5.14"), "{error}");
    }

    #[test]
    fn a_composer_extension_gets_the_php_spelling() {
        let error = import("php-version: 8.5.14\nextensions: [ext-curl]").unwrap_err();
        assert!(
            error.to_string().contains("omit the 'ext-' prefix"),
            "{error}"
        );
    }

    #[test]
    fn an_extension_ripht_cannot_build_is_named() {
        let error = import("php-version: 8.5.14\nextensions: [curl, password-argon2]").unwrap_err();

        assert_eq!(
            error.to_string(),
            "Ripht can't build the extension 'password-argon2'. Remove it from extensions."
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_build_options_for_php_defaults() {
        let imported = import("php-version: 8.5.14\nextensions: [iconv]").unwrap();
        let stage = tempfile::tempdir().unwrap();
        let manifest = render_craft(
            &imported.recipe,
            &std::collections::BTreeMap::new(),
            stage.path(),
        )
        .unwrap();
        assert!(!manifest.contains("build-options:"));
    }
}

#[cfg(unix)]
mod render {
    use super::*;

    /// Renders a `static-php-cli` `craft.yml` manifest for `recipe` when running
    /// `static-php-cli` directly from its source checkout.
    ///
    /// Any source override declared in `recipe` is copied from `archives` into the
    /// existing `staging` directory, verified against its SHA-256 digest, and
    /// referenced by its local `file://` URL in the returned YAML. Keep `staging`
    /// alive until the `static-php-cli` run finishes.
    pub fn render_craft(
        recipe: &RuntimeRecipe,
        archives: &BTreeMap<String, PathBuf>,
        staging: &Path,
    ) -> Result<String, CraftRenderError> {
        ensure_source_archive_names(recipe, archives)?;
        let staging = fs::canonicalize(staging).map_err(|source| CraftRenderError::SourceIo {
            operation: "resolve source staging directory",
            path: staging.to_path_buf(),
            source,
        })?;
        let mut locations = BTreeMap::new();
        for (name, source) in recipe.source_overrides() {
            let suffix = source_archive_suffix(source.location()).ok_or_else(|| {
                CraftRenderError::UnsupportedSourceArchiveFormat {
                    name: name.clone(),
                    location: source.location().to_string(),
                }
            })?;
            let staged = staging.join(format!("{name}{suffix}"));
            stage_source_archive(&archives[name], &staged, name, source.sha256())?;
            locations.insert(name.clone(), file_url(&staged)?);
        }
        Ok(format_craft(recipe, &locations))
    }

    fn ensure_source_archive_names(
        recipe: &RuntimeRecipe,
        archives: &BTreeMap<String, PathBuf>,
    ) -> Result<(), CraftRenderError> {
        if let Some(name) = recipe
            .source_overrides()
            .keys()
            .find(|name| !archives.contains_key(*name))
        {
            return Err(CraftRenderError::MissingSourceArchive { name: name.clone() });
        }
        if let Some(name) = archives
            .keys()
            .find(|name| !recipe.source_overrides().contains_key(*name))
        {
            return Err(CraftRenderError::UnexpectedSourceArchive { name: name.clone() });
        }
        Ok(())
    }

    fn source_archive_suffix(location: &str) -> Option<&'static str> {
        let path = location.split(['?', '#']).next().unwrap_or(location);
        [
            ".tar.bz2", ".tar.gz", ".tar.xz", ".tar.zst", ".tbz2", ".tgz", ".txz", ".zip",
        ]
        .into_iter()
        .find(|suffix| path.ends_with(suffix))
    }

    fn stage_source_archive(
        source_path: &Path,
        staged_path: &Path,
        name: &str,
        expected_sha256: &str,
    ) -> Result<(), CraftRenderError> {
        let metadata =
            fs::symlink_metadata(source_path).map_err(|source| CraftRenderError::SourceIo {
                operation: "inspect source archive",
                path: source_path.to_path_buf(),
                source,
            })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(CraftRenderError::UnsafeSourceArchive {
                name: name.to_string(),
                path: source_path.to_path_buf(),
            });
        }
        let canonical =
            fs::canonicalize(source_path).map_err(|source| CraftRenderError::SourceIo {
                operation: "resolve source archive",
                path: source_path.to_path_buf(),
                source,
            })?;
        let mut source_file =
            File::open(&canonical).map_err(|source| CraftRenderError::SourceIo {
                operation: "open source archive",
                path: canonical.clone(),
                source,
            })?;
        let opened = source_file
            .metadata()
            .map_err(|source| CraftRenderError::SourceIo {
                operation: "inspect opened source archive",
                path: canonical.clone(),
                source,
            })?;
        if !same_file(&opened, &metadata) {
            return Err(CraftRenderError::SourceArchiveChanged {
                name: name.to_string(),
                path: canonical,
            });
        }

        let mut destination = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staged_path)
            .map_err(|source| CraftRenderError::SourceIo {
                operation: "create staged source archive",
                path: staged_path.to_path_buf(),
                source,
            })?;
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            let read = io::Read::read(&mut source_file, &mut buffer).map_err(|source| {
                CraftRenderError::SourceIo {
                    operation: "read source archive",
                    path: canonical.clone(),
                    source,
                }
            })?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
            io::Write::write_all(&mut destination, &buffer[..read]).map_err(|source| {
                CraftRenderError::SourceIo {
                    operation: "write staged source archive",
                    path: staged_path.to_path_buf(),
                    source,
                }
            })?;
        }
        let found = format!("{:x}", digest.finalize());
        if found != expected_sha256 {
            return Err(CraftRenderError::SourceArchiveDigestMismatch {
                name: name.to_string(),
                expected: expected_sha256.to_string(),
                found,
            });
        }
        destination
            .sync_all()
            .map_err(|source| CraftRenderError::SourceIo {
                operation: "sync staged source archive",
                path: staged_path.to_path_buf(),
                source,
            })?;
        let current =
            fs::symlink_metadata(source_path).map_err(|source| CraftRenderError::SourceIo {
                operation: "reinspect source archive",
                path: source_path.to_path_buf(),
                source,
            })?;
        if current.file_type().is_symlink() || !current.is_file() || !same_file(&opened, &current) {
            return Err(CraftRenderError::SourceArchiveChanged {
                name: name.to_string(),
                path: source_path.to_path_buf(),
            });
        }
        Ok(())
    }

    fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;

        left.dev() == right.dev() && left.ino() == right.ino()
    }

    fn file_url(path: &Path) -> Result<String, CraftRenderError> {
        let value = path
            .to_str()
            .ok_or_else(|| CraftRenderError::NonUtf8SourcePath {
                path: path.to_path_buf(),
            })?;
        let mut encoded = String::from("file://");
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
                encoded.push(char::from(byte));
            } else {
                use std::fmt::Write as _;
                write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
            }
        }
        Ok(encoded)
    }

    fn format_craft(recipe: &RuntimeRecipe, source_locations: &BTreeMap<String, String>) -> String {
        let mut lines = vec![
            format!("php-version: {}", yaml_string(recipe.php_version())),
            "clean-build: true".to_string(),
            yaml_sequence(
                "extensions",
                recipe
                    .extensions()
                    .iter()
                    .map(|extension| extension.name().as_str()),
            ),
            yaml_sequence("packages", recipe.packages().iter().map(String::as_str)),
            yaml_sequence(
                "sapi",
                recipe.sapis().iter().map(|sapi| match sapi {
                    BuildSapi::Cli => "cli",
                    BuildSapi::Embed => "embed",
                }),
            ),
        ];

        let configuration = recipe.php_configuration();
        if configuration.file_path().is_some() || configuration.scan_directory().is_some() {
            lines.push("build-options:".to_string());
            if let Some(path) = configuration.file_path() {
                lines.push(format!("  with-config-file-path: {}", yaml_string(path)));
            }
            if let Some(path) = configuration.scan_directory() {
                lines.push(format!(
                    "  with-config-file-scan-dir: {}",
                    yaml_string(path)
                ));
            }
        }

        lines.extend([
            "download-options:".to_string(),
            format!(
                "  prefer-binary: {}",
                matches!(
                    recipe.package_source_policy(),
                    PackageSourcePolicy::PreferBinary
                )
            ),
        ]);
        if !source_locations.is_empty() {
            lines.push("  custom-url:".to_string());
            lines.extend(source_locations.iter().map(|(name, location)| {
                format!("    - {}", yaml_string(&format!("{name}:{location}")))
            }));
        }
        lines.extend([
            "craft-options:".to_string(),
            "  doctor: true".to_string(),
            "  download: true".to_string(),
        ]);
        lines.join("\n") + "\n"
    }

    fn yaml_sequence<'a>(name: &str, values: impl Iterator<Item = &'a str>) -> String {
        let values = values.collect::<Vec<_>>();
        if values.is_empty() {
            return format!("{name}: []");
        }

        let mut lines = Vec::with_capacity(values.len() + 1);
        lines.push(format!("{name}:"));
        lines.extend(
            values
                .into_iter()
                .map(|value| format!("  - {}", yaml_string(value))),
        );
        lines.join("\n")
    }

    fn yaml_string(value: &str) -> String {
        match serde_json::to_string(value) {
            Ok(value) => value,
            Err(error) => unreachable!("serializing a UTF-8 string failed: {error}"),
        }
    }

    /// Failure while rendering a `craft.yml` or staging its source overrides.
    #[derive(Debug, displaydoc::Display)]
    #[non_exhaustive]
    pub enum CraftRenderError {
        /// A required source archive was not supplied.
        #[displaydoc("source override {name:?} has no staged archive")]
        MissingSourceArchive {
            /// Missing artifact name.
            name: String,
        },
        /// An archive was supplied for an artifact the recipe does not override.
        #[displaydoc("source archive {name:?} is not declared by the recipe")]
        UnexpectedSourceArchive {
            /// Unexpected artifact name.
            name: String,
        },
        /// A source URL omits a provider-supported archive suffix.
        #[displaydoc("source override {name:?} has an unsupported archive format: {location}")]
        UnsupportedSourceArchiveFormat {
            /// Artifact name.
            name: String,
            /// Declared source location.
            location: String,
        },
        /// A source archive path is a symlink or non-file.
        #[displaydoc("source override {name:?} must be a regular non-symlink file: {path}")]
        UnsafeSourceArchive {
            /// Artifact name.
            name: String,
            /// Rejected path.
            path: PathBuf,
        },
        /// A source archive changed while it was being copied.
        #[displaydoc("source override {name:?} changed during validation: {path}")]
        SourceArchiveChanged {
            /// Artifact name.
            name: String,
            /// Changed path.
            path: PathBuf,
        },
        /// A source archive does not match its recipe digest.
        #[displaydoc(
            "source override {name:?} digest mismatch: expected {expected}, found {found}"
        )]
        SourceArchiveDigestMismatch {
            /// Artifact name.
            name: String,
            /// Recipe digest.
            expected: String,
            /// Observed digest.
            found: String,
        },
        /// A source archive staging operation failed.
        #[displaydoc("failed to {operation} at {path}: {source}")]
        SourceIo {
            /// Operation that failed.
            operation: &'static str,
            /// Path being accessed.
            path: PathBuf,
            /// Filesystem error.
            source: io::Error,
        },
        /// A staged source path cannot be represented as a provider URL.
        #[displaydoc("staged source path is not UTF-8: {path}")]
        NonUtf8SourcePath {
            /// Rejected path.
            path: PathBuf,
        },
    }

    impl std::error::Error for CraftRenderError {}
}
#[cfg(unix)]
pub use render::{CraftRenderError, render_craft};
