//! Reading and hashing outputs from a finished `static-php-cli` workspace.
//!
//! [`read_static_php_cli_output`] inspects `buildroot/build-manifest.json` and
//! `downloads/.cache.json`, verifies that the target, libc, PHP version, SAPIs,
//! and static extensions match the [`RuntimeRecipe`], and hashes every
//! downloaded archive or source directory to build a [`StaticPhpCliOutput`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
#[cfg(unix)]
use std::fs::{Metadata, symlink_metadata};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use cap_fs_ext::MetadataExt as _;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions as CapOpenOptions};
#[cfg(unix)]
use cap_std::fs::{Metadata as CapMetadata, MetadataExt};
use ripht_runtime_manifest::{
    BuiltExtension, BuiltExtensions, ExtensionArtifact, ExtensionSource, PhpExtensionName,
    RuntimeProfileError,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(windows)]
use crate::windows_file::{
    FileSnapshot, file_metadata, snapshot, snapshot as cap_snapshot, symlink_metadata,
};
use crate::{
    PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLockError,
    RuntimeRecipe, StaticPhpCliOutput,
};

const BUILD_MANIFEST_SCHEMA: u64 = 1;

/// Reads `buildroot/build-manifest.json` and `downloads/.cache.json` from a
/// completed `static-php-cli` workspace, hashing every downloaded artifact and
/// returning a validated [`StaticPhpCliOutput`].
pub fn read_static_php_cli_output(
    recipe: &RuntimeRecipe,
    workspace: &Path,
) -> Result<StaticPhpCliOutput, StaticPhpCliOutputReadError> {
    let (workspace_directory, workspace_snapshot) = open_ambient_directory(workspace)?;
    let buildroot_path = workspace.join("buildroot");
    let (buildroot, buildroot_snapshot) =
        open_verified_directory(&workspace_directory, "buildroot".as_ref(), &buildroot_path)?;
    let downloads_path = workspace.join("downloads");
    let (downloads, downloads_snapshot) =
        open_verified_directory(&workspace_directory, "downloads".as_ref(), &downloads_path)?;
    let manifest_path = workspace.join("buildroot/build-manifest.json");
    let cache_path = workspace.join("downloads/.cache.json");
    let manifest = read_json(&buildroot, "build-manifest.json".as_ref(), &manifest_path)?;
    let cache = read_json(&downloads, ".cache.json".as_ref(), &cache_path)?;

    let schema = pointer_u64(&manifest, "/schema-version", &manifest_path)?;
    if schema != BUILD_MANIFEST_SCHEMA {
        return Err(StaticPhpCliOutputReadError::UnsupportedManifestSchema {
            expected: BUILD_MANIFEST_SCHEMA,
            found: schema,
        });
    }
    let provider_version = pointer_string(&manifest, "/spc-version", &manifest_path)?;
    let platform = pointer_string(&manifest, "/target/platform", &manifest_path)?;
    let expected_platform = provider_platform(recipe)?;
    if platform != expected_platform {
        return Err(StaticPhpCliOutputReadError::TargetMismatch {
            expected: expected_platform.to_string(),
            found: platform.to_string(),
        });
    }
    if let Some(expected) = expected_libc(recipe) {
        let found = manifest.pointer("/target/libc").and_then(Value::as_str);
        if found != Some(expected) {
            return Err(StaticPhpCliOutputReadError::LibcMismatch {
                expected,
                found: found.map(str::to_string),
            });
        }
    }
    let php_version = pointer_string(&manifest, "/targets/php/version", &manifest_path)?;
    let selected_extensions = validate_php_target(recipe, &manifest, &manifest_path)?;
    let packages = manifest
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| missing(&manifest_path, "packages"))?;
    let mut package_names = BTreeSet::new();
    let mut package_extensions = BTreeMap::<String, Option<String>>::new();
    let mut artifact_names = BTreeSet::new();
    for package in packages {
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| missing(&manifest_path, "packages[].name"))?;
        if !package_names.insert(name.to_string()) {
            return Err(StaticPhpCliOutputReadError::DuplicatePackage {
                package: name.to_string(),
            });
        }
        let package_type = package
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| missing(&manifest_path, "packages[].type"))?;
        // A build tool isn't part of the prefix, so it carries no license notice and stays
        // out of the build lock.
        if package_type == "tool" {
            continue;
        }
        let extension = if package_type == "php-extension" {
            let extension = name.strip_prefix("ext-").ok_or_else(|| {
                invalid(
                    &manifest_path,
                    format!("PHP extension package has invalid name {name:?}"),
                )
            })?;
            if PhpExtensionName::new(extension).is_err() {
                return Err(invalid(
                    &manifest_path,
                    format!("PHP extension package has noncanonical name {name:?}"),
                ));
            }
            Some(extension)
        } else {
            None
        };
        let Some(artifact) = package.get("artifact") else {
            return Err(missing(&manifest_path, "packages[].artifact"));
        };
        if artifact.is_null() {
            if let Some(extension) = extension {
                package_extensions.insert(extension.to_string(), None);
            }
            continue;
        }
        let artifact = artifact.as_str().ok_or_else(|| {
            invalid(
                &manifest_path,
                "packages[].artifact must be a string or null",
            )
        })?;
        if let Some(extension) = extension {
            package_extensions.insert(extension.to_string(), Some(artifact.to_string()));
        }
        if !artifact_names.insert(artifact.to_string()) {
            return Err(StaticPhpCliOutputReadError::DuplicateArtifact {
                artifact: artifact.to_string(),
            });
        }
    }
    if artifact_names.is_empty() {
        return Err(invalid(
            &manifest_path,
            "packages contain no resolved artifacts",
        ));
    }
    validate_recipe_selections(recipe, &package_names)?;
    let package_extension_names = package_extensions.keys().collect::<Vec<_>>();
    let selected_extension_names = selected_extensions
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    if !package_extension_names
        .iter()
        .map(|name| name.as_str())
        .eq(selected_extension_names.iter().copied())
    {
        return Err(invalid(
            &manifest_path,
            format!(
                "PHP extension packages differ from the static extension closure: packages {package_extension_names:?}, static {selected_extension_names:?}"
            ),
        ));
    }

    let cache = cache
        .as_object()
        .ok_or_else(|| invalid(&cache_path, "download cache must be an object"))?;
    let mut artifacts = Vec::with_capacity(artifact_names.len());
    let mut artifact_versions = BTreeMap::<String, String>::new();
    for name in artifact_names {
        let record = cache.get(&name).and_then(Value::as_object).ok_or_else(|| {
            StaticPhpCliOutputReadError::MissingCacheEntry {
                artifact: name.clone(),
            }
        })?;
        let selected = select_record(record, recipe.package_source_policy(), platform, &name)?;
        let (entry, kind) = selected;
        let cache_type = entry
            .get("cache_type")
            .and_then(Value::as_str)
            .ok_or_else(|| missing(&cache_path, "cache_type"))?;
        if let Some(version) = entry.get("version").and_then(Value::as_str) {
            artifact_versions.insert(name.clone(), version.to_string());
        }
        let (relative, digest, replay_digest) = match cache_type {
            "archive" => {
                let filename = entry
                    .get("filename")
                    .and_then(Value::as_str)
                    .ok_or_else(|| missing(&cache_path, "filename"))?;
                let relative = safe_child(filename)?;
                let digest = hash_regular_file(
                    &downloads,
                    relative.as_os_str(),
                    &downloads_path.join(&relative),
                )?;
                (relative, digest, None)
            }
            "git" | "directory" => {
                let dirname = entry
                    .get("dirname")
                    .and_then(Value::as_str)
                    .ok_or_else(|| missing(&cache_path, "dirname"))?;
                let relative = safe_child(dirname)?;
                let identity = hash_directory(
                    &downloads,
                    relative.as_os_str(),
                    &downloads_path.join(&relative),
                )?;
                (relative, identity.tree_sha256, Some(identity.replay_sha256))
            }
            other => {
                return Err(StaticPhpCliOutputReadError::UnsupportedCacheType {
                    artifact: name,
                    cache_type: other.to_string(),
                });
            }
        };
        if let Some(source) = recipe.source_overrides().get(&name) {
            if kind != ResolvedArtifactKind::Source {
                return Err(StaticPhpCliOutputReadError::SourceOverrideKind { artifact: name });
            }
            if replay_digest.is_some() {
                return Err(StaticPhpCliOutputReadError::SourceOverrideRepresentation {
                    artifact: name,
                });
            }
            if digest != source.sha256() {
                return Err(StaticPhpCliOutputReadError::SourceOverrideDigestMismatch {
                    artifact: name,
                    expected: source.sha256().to_string(),
                    found: digest,
                });
            }
        }
        let location = recipe
            .source_overrides()
            .get(&name)
            .map(|source| source.location().to_string())
            .unwrap_or_else(|| artifact_location(entry, &relative));
        let artifact = match replay_digest {
            Some(replay_sha256) => {
                ResolvedArtifact::new_directory(name, kind, location, digest, replay_sha256)
            }
            None => ResolvedArtifact::new(name, kind, location, digest),
        }
        .map_err(StaticPhpCliOutputReadError::Artifact)?;
        artifacts.push(artifact);
    }

    verify_opened_directory(
        &workspace_directory,
        "buildroot".as_ref(),
        &buildroot_path,
        &buildroot,
        &buildroot_snapshot,
    )?;
    verify_opened_directory(
        &workspace_directory,
        "downloads".as_ref(),
        &downloads_path,
        &downloads,
        &downloads_snapshot,
    )?;
    verify_ambient_directory(workspace, &workspace_directory, &workspace_snapshot)?;

    let resolved_extensions = build_extension_closure(
        selected_extensions,
        &package_extensions,
        &artifacts,
        &artifact_versions,
        php_version,
        &manifest_path,
    )?;

    Ok(StaticPhpCliOutput::new_validated(
        recipe
            .sha256()
            .map_err(StaticPhpCliOutputReadError::Recipe)?,
        provider_version,
        php_version,
        recipe.target().clone(),
        resolved_extensions,
        artifacts,
    ))
}

/// Extensions the provider compiled statically, with why each is present.
type SelectedExtensions = Vec<(PhpExtensionName, Vec<ExtensionSource>)>;

fn validate_php_target(
    recipe: &RuntimeRecipe,
    manifest: &Value,
    path: &Path,
) -> Result<SelectedExtensions, StaticPhpCliOutputReadError> {
    let version = pointer_string(manifest, "/targets/php/version", path)?;
    if version != recipe.php_version() {
        return Err(invalid(
            path,
            format!(
                "PHP version differs from recipe: expected {:?}, found {version:?}",
                recipe.php_version()
            ),
        ));
    }
    let thread_safety = pointer_string(manifest, "/targets/php/thread-safety", path)?;
    if thread_safety != "nts" {
        return Err(invalid(
            path,
            format!("PHP thread-safety must be \"nts\", found {thread_safety:?}"),
        ));
    }

    let sapis = pointer_string_set(manifest, "/targets/php/sapis", path)?;
    for sapi in recipe.sapis() {
        let name = match sapi {
            crate::BuildSapi::Cli => "cli",
            crate::BuildSapi::Embed => "embed",
        };
        if !sapis.contains(name) {
            return Err(invalid(
                path,
                format!("PHP target omitted recipe SAPI {name:?}"),
            ));
        }
    }

    let all_extensions = pointer_string_set(manifest, "/targets/php/extensions/all", path)?;
    let static_extensions = pointer_string_set(manifest, "/targets/php/extensions/static", path)?;
    let shared_extensions = pointer_string_set(manifest, "/targets/php/extensions/shared", path)?;
    if !shared_extensions.is_empty() {
        return Err(invalid(
            path,
            format!("static PHP runtime declares shared extensions {shared_extensions:?}"),
        ));
    }
    if all_extensions != static_extensions {
        return Err(invalid(
            path,
            format!(
                "all PHP extensions differ from the static extension closure: all {all_extensions:?}, static {static_extensions:?}"
            ),
        ));
    }

    let mut selected = SelectedExtensions::new();
    for extension in static_extensions {
        let name = PhpExtensionName::new(extension).map_err(|_| {
            invalid(
                path,
                format!("noncanonical static PHP extension {extension:?}"),
            )
        })?;
        let sources = match recipe
            .extensions()
            .iter()
            .find(|requested| requested.name() == &name)
        {
            Some(requested) => requested.sources().to_vec(),
            None => vec![ExtensionSource::Dependency],
        };
        selected.push((name, sources));
    }

    for extension in recipe.extensions().iter() {
        if !selected.iter().any(|(name, _)| name == extension.name()) {
            return Err(StaticPhpCliOutputReadError::MissingRecipeExtension {
                extension: extension.name().to_string(),
            });
        }
    }

    Ok(selected)
}

/// Joins the selected closure with the artifacts and versions the provider resolved.
///
/// A package with no artifact of its own is inferred to be compiled from the PHP
/// source tree, and is assigned the PHP version: nothing in the provider output
/// states that, and the inference is unconfirmed for `igbinary` and other PECL
/// packages. A package with an artifact is third-party: it takes the
/// artifact's digest and location from the resolved artifacts, and the version the
/// download cache recorded for that artifact when the cache recorded one.
fn build_extension_closure(
    selected: SelectedExtensions,
    package_artifacts: &BTreeMap<String, Option<String>>,
    artifacts: &[ResolvedArtifact],
    artifact_versions: &BTreeMap<String, String>,
    php_version: &str,
    path: &Path,
) -> Result<BuiltExtensions, StaticPhpCliOutputReadError> {
    let mut built = Vec::with_capacity(selected.len());
    for (name, sources) in selected {
        let extension = match package_artifacts
            .get(name.as_str())
            .and_then(Option::as_ref)
        {
            None => BuiltExtension::builtin(name, sources, Some(php_version.to_string())),
            Some(artifact_name) => {
                let artifact = artifacts
                    .iter()
                    .find(|artifact| artifact.name() == artifact_name)
                    .ok_or_else(|| {
                        invalid(
                            path,
                            format!(
                                "PHP extension {name} names unresolved artifact {artifact_name:?}"
                            ),
                        )
                    })?;
                let reference = ExtensionArtifact::new(artifact.sha256(), artifact.location())
                    .map_err(StaticPhpCliOutputReadError::Extension)?;
                BuiltExtension::third_party(
                    name,
                    sources,
                    artifact_versions.get(artifact_name).cloned(),
                    reference,
                )
            }
        }
        .map_err(StaticPhpCliOutputReadError::Extension)?;
        built.push(extension);
    }
    BuiltExtensions::new(built).map_err(StaticPhpCliOutputReadError::Extension)
}

fn validate_recipe_selections(
    recipe: &RuntimeRecipe,
    packages: &BTreeSet<String>,
) -> Result<(), StaticPhpCliOutputReadError> {
    for extension in recipe.extensions().iter() {
        require_recipe_package(packages, "extension", &format!("ext-{}", extension.name()))?;
    }
    for package in recipe.packages() {
        require_recipe_package(packages, "package", package)?;
    }
    Ok(())
}

fn require_recipe_package(
    packages: &BTreeSet<String>,
    kind: &'static str,
    package: &str,
) -> Result<(), StaticPhpCliOutputReadError> {
    if packages.contains(package) {
        Ok(())
    } else {
        Err(StaticPhpCliOutputReadError::MissingRecipeSelection {
            kind,
            package: package.to_string(),
        })
    }
}

fn select_record<'a>(
    record: &'a serde_json::Map<String, Value>,
    policy: PackageSourcePolicy,
    platform: &str,
    artifact: &str,
) -> Result<(&'a serde_json::Map<String, Value>, ResolvedArtifactKind), StaticPhpCliOutputReadError>
{
    let source = record.get("source").and_then(Value::as_object);
    let binary = record
        .get("binary")
        .and_then(Value::as_object)
        .and_then(|targets| targets.get(platform))
        .and_then(Value::as_object);
    let selected = match policy {
        PackageSourcePolicy::SourceOnly => {
            source.map(|entry| (entry, ResolvedArtifactKind::Source))
        }
        PackageSourcePolicy::PreferBinary => binary
            .map(|entry| (entry, ResolvedArtifactKind::Binary))
            .or_else(|| source.map(|entry| (entry, ResolvedArtifactKind::Source))),
    };
    selected.ok_or_else(|| StaticPhpCliOutputReadError::MissingResolvedInput {
        artifact: artifact.to_string(),
        platform: platform.to_string(),
    })
}

/// The C library a Linux recipe's run must have linked, as Static PHP CLI names it.
fn expected_libc(recipe: &RuntimeRecipe) -> Option<&'static str> {
    match (recipe.target().os(), recipe.target().environment()) {
        (Some("linux"), Some("gnu")) => Some("glibc"),
        (Some("linux"), Some("musl")) => Some("musl"),
        _ => None,
    }
}

fn provider_platform(recipe: &RuntimeRecipe) -> Result<&'static str, StaticPhpCliOutputReadError> {
    match recipe.target().triple() {
        "aarch64-apple-darwin" => Ok("macos-aarch64"),
        "x86_64-apple-darwin" => Ok("macos-x86_64"),
        "aarch64-unknown-linux-gnu" | "aarch64-unknown-linux-musl" => Ok("linux-aarch64"),
        "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl" => Ok("linux-x86_64"),
        "x86_64-pc-windows-msvc" => Ok("windows-x86_64"),
        triple => Err(StaticPhpCliOutputReadError::UnsupportedTarget {
            triple: triple.to_string(),
        }),
    }
}

fn artifact_location(entry: &serde_json::Map<String, Value>, relative: &Path) -> String {
    let config = entry.get("config").and_then(Value::as_object);
    if let Some(url) = config
        .and_then(|config| config.get("url"))
        .and_then(Value::as_str)
    {
        return url.to_string();
    }
    if let Some(repo) = config
        .and_then(|config| config.get("repo"))
        .and_then(Value::as_str)
    {
        return format!("https://github.com/{repo}");
    }
    let downloader = entry
        .get("downloader")
        .and_then(Value::as_str)
        .unwrap_or("static-php-cli");
    let version = entry
        .get("version")
        .and_then(Value::as_str)
        .or_else(|| entry.get("hash").and_then(Value::as_str))
        .unwrap_or("unversioned");
    format!("spc:{downloader}:{}@{version}", relative.display())
}

fn read_json(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Value, StaticPhpCliOutputReadError> {
    let bytes = read_regular_file(directory, name, path)?;
    serde_json::from_slice(&bytes).map_err(|source| StaticPhpCliOutputReadError::Json {
        path: path.to_path_buf(),
        source,
    })
}

fn read_regular_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Vec<u8>, StaticPhpCliOutputReadError> {
    let (mut file, opened) = open_verified_regular(directory, name, path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| io_error("read", path, source))?;
    verify_unchanged(directory, name, path, &file, &opened)?;
    Ok(bytes)
}

fn hash_regular_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<String, StaticPhpCliOutputReadError> {
    let (mut file, opened) = open_verified_regular(directory, name, path)?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|source| io_error("hash", path, source))?;
    verify_unchanged(directory, name, path, &file, &opened)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn open_verified_regular(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(File, FileSnapshot), StaticPhpCliOutputReadError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    let mut options = CapOpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = directory
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error("open", path, source))?;
    let opened = cap_snapshot(&before);
    verify_unchanged(directory, name, path, &file, &opened)?;
    Ok((file, opened))
}

fn verify_unchanged(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    expected: &FileSnapshot,
) -> Result<(), StaticPhpCliOutputReadError> {
    let opened = file_metadata(file).map_err(|source| io_error("inspect", path, source))?;
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if !opened.is_file()
        || opened.nlink() != 1
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || snapshot(&opened) != *expected
        || cap_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn hash_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<DirectoryArtifactIdentity, StaticPhpCliOutputReadError> {
    let (directory, snapshot) = open_verified_directory(parent, name, path)?;
    let identity = archive_directory(&directory, path, io::sink())?;
    verify_opened_directory(parent, name, path, &directory, &snapshot)?;
    Ok(identity)
}

#[cfg(unix)]
pub(crate) fn stage_directory_replay_archive(
    source: &Path,
    destination: impl Write,
) -> Result<DirectoryArtifactIdentity, StaticPhpCliOutputReadError> {
    let (directory, snapshot) = open_ambient_directory(source)?;
    let identity = archive_directory(&directory, source, destination)?;
    verify_ambient_directory(source, &directory, &snapshot)?;
    Ok(identity)
}

#[cfg(unix)]
pub(crate) fn stage_regular_replay_file(
    source: &Path,
    mut destination: impl Write,
) -> Result<String, StaticPhpCliOutputReadError> {
    let name = source
        .file_name()
        .ok_or_else(|| StaticPhpCliOutputReadError::UnsafePath {
            path: source.to_path_buf(),
        })?;
    let parent_path = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (parent, parent_snapshot) = open_ambient_directory(parent_path)?;
    let (mut input, input_snapshot) = open_verified_regular(&parent, name, source)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|source_error| io_error("read", source, source_error))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        destination
            .write_all(&buffer[..read])
            .map_err(|source_error| io_error("write replay artifact for", source, source_error))?;
    }
    destination
        .flush()
        .map_err(|source_error| io_error("flush replay artifact for", source, source_error))?;
    verify_unchanged(&parent, name, source, &input, &input_snapshot)?;
    verify_ambient_directory(parent_path, &parent, &parent_snapshot)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn archive_directory(
    directory: &Dir,
    path: &Path,
    destination: impl Write,
) -> Result<DirectoryArtifactIdentity, StaticPhpCliOutputReadError> {
    let mut digest = Sha256::new();
    let mut archive = tar::Builder::new(DigestWriter::new(destination));
    archive.mode(tar::HeaderMode::Deterministic);
    let files = hash_directory_files(
        directory,
        directory,
        path,
        Path::new(""),
        &mut digest,
        &mut archive,
    )?;
    if files == 0 {
        return Err(StaticPhpCliOutputReadError::EmptyDirectory {
            path: path.to_path_buf(),
        });
    }
    let archive = archive
        .into_inner()
        .map_err(|source| io_error("write replay archive for", path, source))?;
    Ok(DirectoryArtifactIdentity {
        tree_sha256: format!("{:x}", digest.finalize()),
        replay_sha256: archive.sha256(),
    })
}

fn hash_directory_files(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    relative: &Path,
    digest: &mut Sha256,
    archive: &mut tar::Builder<DigestWriter<impl Write>>,
) -> Result<u64, StaticPhpCliOutputReadError> {
    let mut names = directory
        .entries()
        .map_err(|source| io_error("read", &root.join(relative), source))?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name())
                .map_err(|source| io_error("read", &root.join(relative), source))
        })
        .collect::<Result<Vec<OsString>, _>>()?;
    names.sort();
    let mut files = 0_u64;
    for name in names {
        let child_relative = relative.join(&name);
        let child = root.join(&child_relative);
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect", &child, source))?;
        if metadata.file_type().is_symlink() {
            let mut resolving = BTreeSet::new();
            let bytes = read_resolved_symlink_file(
                root_directory,
                directory,
                root,
                relative,
                &name,
                &child_relative,
                &mut resolving,
            )?;
            append_directory_file(&child_relative, &child, &bytes, digest, archive)?;
            files =
                files
                    .checked_add(1)
                    .ok_or_else(|| StaticPhpCliOutputReadError::UnsafePath {
                        path: root.to_path_buf(),
                    })?;
        } else if metadata.is_dir() {
            let (child_directory, child_snapshot) =
                open_verified_directory(directory, &name, &child)?;
            files = files
                .checked_add(hash_directory_files(
                    root_directory,
                    &child_directory,
                    root,
                    &child_relative,
                    digest,
                    archive,
                )?)
                .ok_or_else(|| StaticPhpCliOutputReadError::UnsafePath {
                    path: root.to_path_buf(),
                })?;
            verify_opened_directory(directory, &name, &child, &child_directory, &child_snapshot)?;
        } else if metadata.is_file() {
            let bytes = read_regular_file(directory, &name, &child)?;
            append_directory_file(&child_relative, &child, &bytes, digest, archive)?;
            files =
                files
                    .checked_add(1)
                    .ok_or_else(|| StaticPhpCliOutputReadError::UnsafePath {
                        path: root.to_path_buf(),
                    })?;
        } else {
            return Err(StaticPhpCliOutputReadError::UnsafePath { path: child });
        }
    }
    Ok(files)
}

fn read_resolved_symlink_file(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    directory_relative: &Path,
    name: &OsStr,
    link_relative: &Path,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<Vec<u8>, StaticPhpCliOutputReadError> {
    if !resolving.insert(link_relative.to_path_buf()) {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: root.join(link_relative),
        });
    }

    let link = root.join(link_relative);
    let (target, snapshot) = read_verified_symlink_target(directory, name, &link)?;
    let target = normalize_symlink_target(directory_relative, &target)
        .ok_or_else(|| StaticPhpCliOutputReadError::UnsafePath { path: link.clone() })?;
    let bytes = read_resolved_file_at_root(root_directory, root, &target, resolving)?;
    verify_symlink_unchanged(directory, name, &link, &snapshot)?;
    resolving.remove(link_relative);
    Ok(bytes)
}

fn read_resolved_file_at_root(
    root_directory: &Dir,
    root: &Path,
    relative: &Path,
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<Vec<u8>, StaticPhpCliOutputReadError> {
    let components = relative.iter().map(OsStr::to_os_string).collect::<Vec<_>>();
    read_resolved_file_components(
        root_directory,
        root_directory,
        root,
        Path::new(""),
        &components,
        resolving,
    )
}

fn read_resolved_file_components(
    root_directory: &Dir,
    directory: &Dir,
    root: &Path,
    directory_relative: &Path,
    components: &[OsString],
    resolving: &mut BTreeSet<PathBuf>,
) -> Result<Vec<u8>, StaticPhpCliOutputReadError> {
    let Some((name, remaining)) = components.split_first() else {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: root.join(directory_relative),
        });
    };
    let child_relative = directory_relative.join(name);
    let child = root.join(&child_relative);
    let metadata = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", &child, source))?;

    if remaining.is_empty() {
        if metadata.is_file() {
            return read_regular_file(directory, name, &child);
        }
        if metadata.file_type().is_symlink() {
            return read_resolved_symlink_file(
                root_directory,
                directory,
                root,
                directory_relative,
                name,
                &child_relative,
                resolving,
            );
        }
        return Err(StaticPhpCliOutputReadError::UnsafePath { path: child });
    }
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(StaticPhpCliOutputReadError::UnsafePath { path: child });
    }

    let (child_directory, child_snapshot) = open_verified_directory(directory, name, &child)?;
    let bytes = read_resolved_file_components(
        root_directory,
        &child_directory,
        root,
        &child_relative,
        remaining,
        resolving,
    )?;
    verify_opened_directory(directory, name, &child, &child_directory, &child_snapshot)?;
    Ok(bytes)
}

fn read_verified_symlink_target(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(PathBuf, FileSnapshot), StaticPhpCliOutputReadError> {
    read_verified_symlink_target_with(directory, name, path, || {})
}

fn read_verified_symlink_target_with(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    after_read: impl FnOnce(),
) -> Result<(PathBuf, FileSnapshot), StaticPhpCliOutputReadError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if !before.file_type().is_symlink() || before.nlink() != 1 {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    let snapshot = cap_snapshot(&before);
    let target = directory
        .read_link(name)
        .map_err(|source| io_error("read symbolic link", path, source))?;
    after_read();
    verify_symlink_unchanged(directory, name, path, &snapshot)?;
    Ok((target, snapshot))
}

fn verify_symlink_unchanged(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    expected: &FileSnapshot,
) -> Result<(), StaticPhpCliOutputReadError> {
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if !current.file_type().is_symlink()
        || current.nlink() != 1
        || cap_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn normalize_symlink_target(parent: &Path, target: &Path) -> Option<PathBuf> {
    if target.is_absolute() {
        return None;
    }

    let mut normalized = parent.to_path_buf();
    for component in target.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(component) => normalized.push(component),
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            std::path::Component::Prefix(_) | std::path::Component::RootDir => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

fn append_directory_file(
    relative: &Path,
    path: &Path,
    bytes: &[u8],
    digest: &mut Sha256,
    archive: &mut tar::Builder<DigestWriter<impl Write>>,
) -> Result<(), StaticPhpCliOutputReadError> {
    let relative_text =
        relative
            .to_str()
            .ok_or_else(|| StaticPhpCliOutputReadError::NonUtf8Path {
                path: relative.to_path_buf(),
            })?;
    digest.update((relative_text.len() as u64).to_be_bytes());
    digest.update(relative_text.as_bytes());
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    archive
        .append_data(&mut header, relative, bytes)
        .map_err(|source| io_error("write replay archive for", path, source))?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryArtifactIdentity {
    pub(crate) tree_sha256: String,
    pub(crate) replay_sha256: String,
}

struct DigestWriter<W> {
    inner: W,
    digest: Sha256,
}

impl<W> DigestWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
        }
    }

    fn sha256(self) -> String {
        format!("{:x}", self.digest.finalize())
    }
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.digest.update(&buffer[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn open_ambient_directory(path: &Path) -> Result<(Dir, FileSnapshot), StaticPhpCliOutputReadError> {
    let before = symlink_metadata(path).map_err(|source| io_error("inspect", path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error("open", path, source))?;
    let expected = snapshot(&before);
    verify_ambient_directory(path, &directory, &expected)?;
    Ok((directory, expected))
}

fn verify_ambient_directory(
    path: &Path,
    directory: &Dir,
    expected: &FileSnapshot,
) -> Result<(), StaticPhpCliOutputReadError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error("inspect", path, source))?;
    let current = symlink_metadata(path).map_err(|source| io_error("inspect", path, source))?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || cap_snapshot(&opened) != *expected
        || snapshot(&current) != *expected
    {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn open_verified_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(Dir, FileSnapshot), StaticPhpCliOutputReadError> {
    let before = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    let directory = parent
        .open_dir_nofollow(name)
        .map_err(|source| io_error("open", path, source))?;
    let expected = cap_snapshot(&before);
    verify_opened_directory(parent, name, path, &directory, &expected)?;
    Ok((directory, expected))
}

fn verify_opened_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    expected: &FileSnapshot,
) -> Result<(), StaticPhpCliOutputReadError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error("inspect", path, source))?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || cap_snapshot(&opened) != *expected
        || cap_snapshot(&current) != *expected
    {
        return Err(StaticPhpCliOutputReadError::UnsafePath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

#[cfg(unix)]
fn file_metadata(file: &File) -> io::Result<Metadata> {
    file.metadata()
}

#[cfg(unix)]
fn snapshot(metadata: &Metadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    }
}

#[cfg(unix)]
fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    }
}

fn safe_child(value: &str) -> Result<PathBuf, StaticPhpCliOutputReadError> {
    let path = Path::new(value);
    if value.is_empty() || path.components().count() != 1 || value == "." || value == ".." {
        return Err(StaticPhpCliOutputReadError::UnsafeRelativePath {
            path: path.to_path_buf(),
        });
    }
    Ok(path.to_path_buf())
}

fn pointer_string<'a>(
    value: &'a Value,
    pointer: &'static str,
    path: &Path,
) -> Result<&'a str, StaticPhpCliOutputReadError> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or_else(|| missing(path, pointer))
}

fn pointer_u64(
    value: &Value,
    pointer: &'static str,
    path: &Path,
) -> Result<u64, StaticPhpCliOutputReadError> {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .ok_or_else(|| missing(path, pointer))
}

fn pointer_string_set<'a>(
    value: &'a Value,
    pointer: &'static str,
    path: &Path,
) -> Result<BTreeSet<&'a str>, StaticPhpCliOutputReadError> {
    let values = value
        .pointer(pointer)
        .and_then(Value::as_array)
        .ok_or_else(|| missing(path, pointer))?;
    let mut output = BTreeSet::new();
    for value in values {
        let value = value.as_str().ok_or_else(|| missing(path, pointer))?;
        if !output.insert(value) {
            return Err(invalid(path, format!("{pointer} repeats {value:?}")));
        }
    }
    Ok(output)
}

fn missing(path: &Path, field: &'static str) -> StaticPhpCliOutputReadError {
    StaticPhpCliOutputReadError::InvalidManifest {
        path: path.to_path_buf(),
        reason: format!("missing or invalid {field}"),
    }
}

fn invalid(path: &Path, reason: impl Into<String>) -> StaticPhpCliOutputReadError {
    StaticPhpCliOutputReadError::InvalidManifest {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn io_error(
    operation: &'static str,
    path: &Path,
    source: io::Error,
) -> StaticPhpCliOutputReadError {
    StaticPhpCliOutputReadError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

/// Errors returned when reading or hashing a finished `static-php-cli` workspace.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StaticPhpCliOutputReadError {
    /// The canonical recipe identity could not be computed.
    #[error("could not compute runtime recipe identity: {0}")]
    Recipe(#[source] crate::RuntimeRecipeJsonError),
    /// A filesystem operation failed.
    #[error("failed to {operation} Static PHP CLI output {path}: {source}")]
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// A provider JSON file is malformed.
    #[error("invalid Static PHP CLI JSON {path}: {source}")]
    Json {
        /// JSON file.
        path: PathBuf,
        /// Parse error.
        #[source]
        source: serde_json::Error,
    },
    /// A provider JSON file omits or mis-types a required value.
    #[error("invalid Static PHP CLI manifest {path}: {reason}")]
    InvalidManifest {
        /// Manifest path.
        path: PathBuf,
        /// Exact refusal reason.
        reason: String,
    },
    /// The build manifest uses another schema.
    #[error("unsupported Static PHP CLI build-manifest schema {found}; expected {expected}")]
    UnsupportedManifestSchema {
        /// Supported schema.
        expected: u64,
        /// Observed schema.
        found: u64,
    },
    /// The runtime recipe target has no Static PHP CLI platform spelling.
    #[error("unsupported Static PHP CLI target {triple:?}")]
    UnsupportedTarget {
        /// Rejected target triple.
        triple: String,
    },
    /// The provider output target differs from the recipe.
    #[error("Static PHP CLI output target mismatch: expected {expected:?}, found {found:?}")]
    TargetMismatch {
        /// Recipe-derived provider platform.
        expected: String,
        /// Manifest platform.
        found: String,
    },
    /// A Linux run linked another C library than the recipe's target names.
    #[error("Static PHP CLI output libc mismatch: expected {expected:?}, found {found:?}")]
    LibcMismatch {
        /// The libc the recipe's target requires.
        expected: &'static str,
        /// The libc the build manifest recorded, if any.
        found: Option<String>,
    },
    /// The build manifest repeats one artifact identity.
    #[error("Static PHP CLI build manifest repeats artifact {artifact:?}")]
    DuplicateArtifact {
        /// Repeated artifact.
        artifact: String,
    },
    /// The build manifest repeats one resolved package.
    #[error("Static PHP CLI build manifest repeats package {package:?}")]
    DuplicatePackage {
        /// Repeated package.
        package: String,
    },
    /// The provider output omitted one selection requested by the recipe.
    #[error("Static PHP CLI output omitted recipe {kind} package {package:?}")]
    MissingRecipeSelection {
        /// Selection category.
        kind: &'static str,
        /// Provider package spelling.
        package: String,
    },
    /// The resolved static closure omitted one extension requested by the recipe.
    #[error("Static PHP CLI output omitted recipe extension {extension:?}")]
    MissingRecipeExtension {
        /// Missing canonical extension name.
        extension: String,
    },
    /// A built artifact has no download-cache entry.
    #[error("Static PHP CLI download cache has no entry for artifact {artifact:?}")]
    MissingCacheEntry {
        /// Missing artifact.
        artifact: String,
    },
    /// The recipe's resolution policy has no matching cached input.
    #[error("Static PHP CLI resolved no usable input for {artifact:?} on {platform:?}")]
    MissingResolvedInput {
        /// Unresolved artifact.
        artifact: String,
        /// Provider platform.
        platform: String,
    },
    /// The cache selected an input representation Ripht cannot identify safely.
    #[error("unsupported Static PHP CLI cache type {cache_type:?} for {artifact:?}")]
    UnsupportedCacheType {
        /// Artifact name.
        artifact: String,
        /// Cache type.
        cache_type: String,
    },
    /// A provider path escapes its fixed download directory.
    #[error("unsafe Static PHP CLI relative path {path}")]
    UnsafeRelativePath {
        /// Rejected relative path.
        path: PathBuf,
    },
    /// Provider output contains an unsafe link or unsupported file shape.
    #[error("unsafe Static PHP CLI output path {path}")]
    UnsafePath {
        /// Rejected path.
        path: PathBuf,
    },
    /// A directory-backed source contains no files.
    #[error("Static PHP CLI source directory is empty: {path}")]
    EmptyDirectory {
        /// Empty source directory.
        path: PathBuf,
    },
    /// A source tree contains a path that cannot enter deterministic JSON identity.
    #[error("Static PHP CLI source path is not UTF-8: {path:?}")]
    NonUtf8Path {
        /// Rejected path.
        path: PathBuf,
    },
    /// A digest-pinned source override resolved as a binary artifact.
    #[error("Static PHP CLI resolved source override {artifact:?} as a binary artifact")]
    SourceOverrideKind {
        /// Mismatched artifact.
        artifact: String,
    },
    /// A digest-pinned source override resolved as a directory tree.
    #[error("Static PHP CLI resolved source override {artifact:?} as a directory")]
    SourceOverrideRepresentation {
        /// Mismatched artifact.
        artifact: String,
    },
    /// Provider output differs from the source bytes validated before execution.
    #[error(
        "Static PHP CLI source override {artifact:?} digest mismatch: expected {expected}, found {found}"
    )]
    SourceOverrideDigestMismatch {
        /// Mismatched artifact.
        artifact: String,
        /// Recipe digest.
        expected: String,
        /// Provider output digest.
        found: String,
    },
    /// One resolved artifact violates the build-lock contract.
    #[error(transparent)]
    Artifact(#[from] RuntimeBuildLockError),
    /// One built extension record violates the runtime-profile contract.
    #[error("invalid built extension record: {0}")]
    Extension(#[source] RuntimeProfileError),
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use cap_std::ambient_authority;
    use cap_std::fs::Dir;

    use super::{StaticPhpCliOutputReadError, read_verified_symlink_target_with};

    #[test]
    fn symlink_replacement_during_target_read_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("target"), b"target").unwrap();
        symlink("target", root.path().join("link")).unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        let result = read_verified_symlink_target_with(
            &directory,
            "link".as_ref(),
            &root.path().join("link"),
            || {
                fs::rename(root.path().join("link"), root.path().join("old-link")).unwrap();
                symlink("target", root.path().join("link")).unwrap();
            },
        );

        assert!(matches!(
            result.unwrap_err(),
            StaticPhpCliOutputReadError::UnsafePath { .. }
        ));
    }
}
