//! Recording the recipe, build lock, and link plan inside a Windows static PHP
//! prefix built by `static-php-cli`.
//!
//! On Windows (`x86_64-pc-windows-msvc`), `static-php-cli` stages `include\`
//! and `lib\`; [`record_static_php_cli_windows_provenance`] reads the build
//! workspace, generates `lib\ripht-link-plan.json`, and writes
//! `ripht\ripht-recipe.json` and `ripht\build-lock.json`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::{
    LINK_PLAN, LinkPlanGenerateError, ProviderPin, generate_windows_link_plan,
    inspect_link_plan_from_bytes,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::provider_output::{ProviderOutputError, patched_files_sha256, source_build_lock};
use crate::runtime_build::{RECIPE_FILE, WINDOWS_BUILD_LOCK_FILE, WINDOWS_PROVENANCE_DIRECTORY};
use crate::spc_output::{StaticPhpCliOutputReadError, read_static_php_cli_output};
use crate::{
    RuntimeBuildLock, RuntimeBuildLockJsonError, RuntimeRecipe, RuntimeRecipeJsonError,
    windows_file,
};

/// The only target a Windows prefix is staged for.
const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";
const WINDOWS_TARGET_ENV: &str = "msvc";

/// Writes `ripht\ripht-recipe.json`, `ripht\build-lock.json`, and
/// `lib\ripht-link-plan.json` into a Windows static PHP `prefix` built by
/// `static-php-cli` in `workspace`, returning the validated [`RuntimeBuildLock`].
///
/// `provider` identifies the `static-php-cli` source tree and `spc_libs` is the
/// output of `spc spc-config <extensions> --libs`. Fails if any of the three
/// destination files already exists or if the generated link plan does not pass
/// validation, and leaves none of the three behind when it fails.
pub fn record_static_php_cli_windows_provenance(
    recipe: &RuntimeRecipe,
    workspace: &Path,
    prefix: &Path,
    provider: ProviderPin,
    spc_libs: &str,
) -> Result<RuntimeBuildLock, StaticPhpCliWindowsProvenanceError> {
    let triple = recipe.target().as_str();
    if triple != WINDOWS_TARGET {
        return Err(StaticPhpCliWindowsProvenanceError::UnsupportedTarget {
            triple: triple.to_string(),
        });
    }
    let provenance = prefix.join(WINDOWS_PROVENANCE_DIRECTORY);
    let destinations = [
        provenance.join(RECIPE_FILE),
        provenance.join(WINDOWS_BUILD_LOCK_FILE),
        prefix.join("lib").join(LINK_PLAN),
    ];
    for path in &destinations {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error("inspect", path, source)),
            Ok(_) => {
                return Err(StaticPhpCliWindowsProvenanceError::Exists { path: path.clone() });
            }
        }
    }

    let output = read_static_php_cli_output(recipe, workspace)?;
    let build_lock = source_build_lock(recipe, output, provider)?;
    let php_source = build_lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "php-src")
        .ok_or(ProviderOutputError::MissingPhpSource)?;
    let source_root = workspace.join("source").join("php-src");
    let patched_files_sha256 = patched_files_sha256(&source_root, patched_file_sha256)?;
    let arch = recipe.target().arch();

    let generated = generate_windows_link_plan(arch, WINDOWS_TARGET_ENV, prefix, spc_libs)
        .map_err(StaticPhpCliWindowsProvenanceError::Generate)?;
    let mut plan: Value = serde_json::from_slice(&generated)
        .map_err(|error| StaticPhpCliWindowsProvenanceError::LinkPlan(error.to_string()))?;
    plan["source_inputs"] = json!({
        "php_version": recipe.php_version(),
        "php_tarball": php_source.location(),
        "php_tarball_hash": php_source.sha256(),
        "patched_files_sha256": patched_files_sha256,
        "build_lock_sha256": build_lock.sha256()?,
        "staticphp_builder_sha256": build_lock.provider().executable_sha256(),
    });
    let plan = plan.to_string().into_bytes();
    inspect_link_plan_from_bytes(
        "windows",
        arch,
        WINDOWS_TARGET_ENV,
        prefix,
        &plan,
        "generated Windows link plan",
    )
    .map_err(StaticPhpCliWindowsProvenanceError::LinkPlan)?;

    let [recipe_path, build_lock_path, plan_path] = &destinations;
    write_new_files([
        (recipe_path, recipe.to_json()?.as_bytes()),
        (build_lock_path, build_lock.to_json()?.as_bytes()),
        (plan_path, &plan),
    ])?;

    Ok(build_lock)
}

/// Errors returned when recording Windows prefix provenance and link-plan files.
///
/// A failed call removes the files it wrote, so it can be repeated.
#[derive(Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum StaticPhpCliWindowsProvenanceError {
    /// The recipe targets something other than 64-bit Windows MSVC.
    #[displaydoc("a Windows PHP prefix targets {WINDOWS_TARGET:}, not {triple}")]
    UnsupportedTarget {
        /// The recipe's target.
        triple: String,
    },
    /// A provenance file already exists in the prefix.
    #[displaydoc("{path} already exists")]
    Exists {
        /// The existing file.
        path: PathBuf,
    },
    /// static-php-cli did not produce the expected files and build metadata.
    #[displaydoc("{0}")]
    Output(StaticPhpCliOutputReadError),
    /// The run's output disagrees with its recipe or provider.
    #[displaydoc("{0}")]
    Lock(ProviderOutputError),
    /// A patched php-src file is a link or not a regular file.
    #[displaydoc("unsafe patched PHP source {path}")]
    UnsafeSource {
        /// The refused file.
        path: PathBuf,
    },
    /// The link plan could not be generated from the prefix and `spc_libs`.
    #[displaydoc("cannot generate the Windows link plan: {0}")]
    Generate(LinkPlanGenerateError),
    /// The generated link plan fails the static-prefix contract.
    #[displaydoc("generated Windows link plan is invalid: {0}")]
    LinkPlan(String),
    /// The build lock could not be serialized.
    #[displaydoc("{0}")]
    BuildLockJson(RuntimeBuildLockJsonError),
    /// The recipe could not be serialized.
    #[displaydoc("{0}")]
    RecipeJson(RuntimeRecipeJsonError),
    /// A filesystem operation failed.
    #[displaydoc("failed to {operation} {path}: {source}")]
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The path involved.
        path: PathBuf,
        /// The operating-system failure.
        source: io::Error,
    },
}

impl std::error::Error for StaticPhpCliWindowsProvenanceError {}

impl From<StaticPhpCliOutputReadError> for StaticPhpCliWindowsProvenanceError {
    fn from(error: StaticPhpCliOutputReadError) -> Self {
        Self::Output(error)
    }
}

impl From<ProviderOutputError> for StaticPhpCliWindowsProvenanceError {
    fn from(error: ProviderOutputError) -> Self {
        Self::Lock(error)
    }
}

impl From<RuntimeBuildLockJsonError> for StaticPhpCliWindowsProvenanceError {
    fn from(error: RuntimeBuildLockJsonError) -> Self {
        Self::BuildLockJson(error)
    }
}

impl From<RuntimeRecipeJsonError> for StaticPhpCliWindowsProvenanceError {
    fn from(error: RuntimeRecipeJsonError) -> Self {
        Self::RecipeJson(error)
    }
}

/// The digest of one patched php-src file, read through the handle whose
/// metadata names a regular file with one link, or `None` when the tree lacks it.
fn patched_file_sha256(path: &Path) -> Result<Option<String>, StaticPhpCliWindowsProvenanceError> {
    let mut file = match windows_file::open_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("open", path, source)),
    };
    let metadata =
        windows_file::file_metadata(&file).map_err(|source| io_error("inspect", path, source))?;
    if !windows_file::is_single_regular_file(&metadata) {
        return Err(StaticPhpCliWindowsProvenanceError::UnsafeSource {
            path: path.to_path_buf(),
        });
    }
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|source| io_error("read", path, source))?;

    Ok(Some(format!("{:x}", digest.finalize())))
}

/// Creates every file, or none of them when one can't be written.
fn write_new_files(files: [(&Path, &[u8]); 3]) -> Result<(), StaticPhpCliWindowsProvenanceError> {
    let mut created = Vec::with_capacity(files.len());

    let written = files.into_iter().try_for_each(|(path, bytes)| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|source| io_error("create", path, source))?;
        created.push(path);

        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|source| io_error("write", path, source))
    });

    if written.is_err() {
        for path in created {
            let _ = fs::remove_file(path);
        }
    }

    written
}

fn io_error(
    operation: &'static str,
    path: &Path,
    source: io::Error,
) -> StaticPhpCliWindowsProvenanceError {
    StaticPhpCliWindowsProvenanceError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_write_leaves_none_of_the_files_and_keeps_an_existing_one() {
        let root = tempfile::tempdir().unwrap();
        let [recipe, build_lock, plan] =
            ["recipe.json", "build-lock.json", "plan.json"].map(|name| root.path().join(name));
        let write = || {
            write_new_files([
                (&recipe, b"recipe"),
                (&build_lock, b"build lock"),
                (&plan, b"plan"),
            ])
        };
        fs::write(&plan, b"existing").unwrap();

        assert!(matches!(
            write().unwrap_err(),
            StaticPhpCliWindowsProvenanceError::Io { operation: "create", path, .. } if path == plan
        ));
        assert!(!recipe.exists() && !build_lock.exists());
        assert_eq!(fs::read(&plan).unwrap(), b"existing");

        fs::remove_file(&plan).unwrap();
        write().unwrap();
        assert_eq!(fs::read(&recipe).unwrap(), b"recipe");
    }
}
