//! Verifying and installing the PHP build shipped alongside a `ripht` release.
//!
//! Release archives unpack with `bin/ripht` next to a `runtime/` directory
//! containing the matching PHP build. On first use—when no default build is
//! selected yet—[`install`] verifies that `runtime/` matches the running
//! executable's SHA-256 digest and PHP version, installs it into the local
//! build store, names it after its PHP version, and sets it as the default.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ripht::advanced::build::{BuildLease, BuildStore, BuildStoreError, LINK_PLAN_SCHEMA_VERSION};
use ripht::{PhpBuild, PhpBuildError, RiphtConfig};
use ripht_runtime_manifest::{BuildId, BuildName};
use sha2::{Digest, Sha256};

use crate::locations::served_store_path_if_available;
use crate::problem::Problem;
use crate::render_problem;

pub(crate) type StoreError = BuildStoreError<PhpBuildError>;
pub(crate) type Validator = fn(&Path) -> Result<(), PhpBuildError>;

/// Structural validation callback passed to [`BuildStore::open`]: confirms the
/// build directory opens as a valid [`PhpBuild`].
pub(crate) fn load_bundle(path: &Path) -> Result<(), PhpBuildError> {
    PhpBuild::open(path).map(|_| ())
}

/// Formats a [`BuildStoreError`] as a CLI error (plain text or JSON) with its
/// stable error code.
pub(crate) fn store_failure(
    json: bool,
    label: &'static str,
    error: &StoreError,
) -> Box<dyn std::error::Error> {
    render_problem(json, label, None, Problem::store(error))
}

pub(crate) fn install(
    executable: &Path,
    config: &RiphtConfig,
    announce: bool,
) -> Result<Option<BuildLease>, Box<Problem>> {
    let Some(runtime) = locate(executable)? else {
        return Ok(None);
    };
    let Some(path) = served_store_path_if_available(config).map_err(|error| failure(&error))?
    else {
        return Ok(None);
    };
    if present(&path.join("current"))? {
        return Ok(None);
    }

    let validator: Validator = load_bundle;
    let store = BuildStore::open(&path, validator).map_err(|error| failure(&error))?;
    if let Some(lease) = store
        .lease_default_worker()
        .map_err(|error| failure(&error))?
    {
        return Ok(Some(lease));
    }
    verify(executable, &runtime)?;
    let version = ripht::execution::PHP_VERSION;
    let name = BuildName::parse(version).map_err(|error| failure(&error))?;
    if announce {
        let _ = writeln!(
            io::stderr().lock(),
            "Setting up PHP {version} that came with Ripht (one time)…"
        );
    }
    let outcome = store
        .install(&runtime, None)
        .map_err(|error| failure(&error))?;
    let lease = store
        .lease_worker(&outcome.build_id)
        .map_err(|error| failure(&error))?;
    match store.name_build(&name, lease.build_id()) {
        Ok(()) => {}
        Err(BuildStoreError::BuildNameTaken { .. }) => {
            replace_older_build(&store, &name, lease.build_id())
                .map_err(|error| failure(&error))?;
        }
        Err(error) => return Err(failure(&error)),
    }
    if store
        .select_named_if_unset(&name, lease.build_id())
        .map_err(|error| failure(&error))?
    {
        if announce {
            let _ = writeln!(
                io::stderr().lock(),
                "Using PHP {version} (came with Ripht) as your default. Change it with `ripht use`."
            );
        }
        return Ok(Some(lease));
    }
    store
        .lease_default_worker()
        .map_err(|error| failure(&error))
}

/// Returns the schema error if `build` was staged by an older Ripht whose link
/// plan schema is below [`LINK_PLAN_SCHEMA_VERSION`].
pub(crate) fn made_by_older_ripht(build: &Path) -> Option<PhpBuildError> {
    PhpBuild::check_link_plan_schema(build).err().filter(|error| {
        matches!(error, PhpBuildError::UnsupportedLinkPlanSchema { found, .. } if *found < LINK_PLAN_SCHEMA_VERSION)
    })
}

/// Reassigns `name` to `replacement` only if the build currently holding `name`
/// was created by an older Ripht; otherwise returns `BuildNameTaken`.
pub(crate) fn replace_older_build<V, E>(
    store: &BuildStore<V>,
    name: &BuildName,
    replacement: &BuildId,
) -> Result<bool, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: std::fmt::Display,
{
    match store.named_builds()?.get(name) {
        Some(held) if made_by_older_ripht(&store.generation_path(held)).is_some() => {
            store.replace_name(name, held, replacement)
        }
        _ => Err(BuildStoreError::BuildNameTaken { name: name.clone() }),
    }
}

pub(crate) fn locate(executable: &Path) -> Result<Option<PathBuf>, Box<Problem>> {
    let Some(release) = executable
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
    else {
        return Ok(None);
    };
    let runtime = release.join("runtime");
    if !present(&runtime)? {
        return Ok(None);
    }
    if !present(&runtime.join("ripht-runtime.json"))? && runtime.join("default").is_dir() {
        return Ok(None);
    }
    Ok(Some(runtime))
}

pub(crate) fn verify(
    executable: &Path,
    runtime: &Path,
) -> Result<(String, PhpBuild), Box<Problem>> {
    let reinstall = "Reinstall Ripht from https://github.com/riphtstack/ripht/releases.";
    let bundle = PhpBuild::open(runtime).map_err(|error| {
        Box::new(
            Problem::reported(
                "bundled_php_failed",
                format!(
                    "Ripht couldn't verify the PHP build at '{}'. {reinstall}",
                    runtime.display()
                ),
            )
            .debug(error),
        )
    })?;
    let metadata = bundle.metadata();
    let digest = executable_digest(executable).map_err(|error| failure(&error))?;
    if metadata.php_version() != ripht::execution::PHP_VERSION
        || metadata.artifact_digests().worker() != digest
    {
        return Err(Box::new(Problem::reported(
            "bundled_php_mismatch",
            format!(
                "The PHP build at '{}' belongs to a different executable. {reinstall}",
                runtime.display()
            ),
        )));
    }

    Ok((digest, bundle))
}

pub(crate) fn executable_digest(executable: &Path) -> io::Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(executable)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn present(path: &Path) -> Result<bool, Box<Problem>> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(failure(&error)),
    }
}

fn failure(error: &dyn std::error::Error) -> Box<Problem> {
    Problem::with_debug(
        "bundled_php_failed",
        "Ripht couldn't set up the PHP build that came with it.",
        error,
    )
}
