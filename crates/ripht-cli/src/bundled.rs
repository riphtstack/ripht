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

use ripht::advanced::build::{BuildLease, BuildPublicationOutcome, BuildStore, BuildStoreError};
use ripht::advanced::execution::php_path;
use ripht::{Config, PhpBuild, PhpBuildError};
use ripht_runtime_manifest::BuildName;
use sha2::{Digest, Sha256};

use crate::locations::{home_problem, served_store_path_if_available};
use crate::made_by::MadeBy;
use crate::problem::{CliProblemCode, Problem};
use crate::render_problem;
use crate::waiting::announce_store_wait;

pub(crate) type StoreError = BuildStoreError<PhpBuildError>;
pub(crate) type Validator = fn(&Path) -> Result<(), PhpBuildError>;

/// Structural validation callback passed to [`BuildStore::open`]: confirms the
/// build directory opens as a valid [`PhpBuild`].
pub(crate) fn ensure_php_build(path: &Path) -> Result<(), PhpBuildError> {
    PhpBuild::open(path).map(|_| ())
}

/// Formats a [`BuildStoreError`] as a CLI error (plain text or JSON) with its
/// stable error code.
pub(crate) fn store_failure(
    json: bool,
    label: crate::problem::CommandName,
    error: &StoreError,
) -> Box<dyn std::error::Error> {
    render_problem(json, label, None, Problem::store(error))
}

pub(crate) fn install(
    executable: &Path,
    config: &Config,
    announce: bool,
) -> Result<Option<BuildLease>, Box<Problem>> {
    let Some(runtime) = locate(executable)? else {
        return Ok(None);
    };
    let Some(path) =
        served_store_path_if_available(config).map_err(|error| Box::new(home_problem(&error)))?
    else {
        return Ok(None);
    };
    if path_exists(&path.join("current"))? {
        return Ok(None);
    }

    let validator: Validator = ensure_php_build;
    let store = BuildStore::open(&path, validator).map_err(|error| unusable_store(&error))?;
    if let Some(lease) = store
        .lease_default_worker()
        .map_err(|error| unusable_store(&error))?
    {
        return Ok(Some(lease));
    }
    verify(executable, &runtime)?;
    let version = ripht::execution::PHP_VERSION;
    let name = BuildName::parse(version).expect("a PHP version is a build name");
    if announce {
        let _ = writeln!(
            io::stderr().lock(),
            "Setting up PHP {version} that came with Ripht (one time)…"
        );
    }
    if announce {
        announce_store_wait(&path);
    }
    let outcome = install_named(&store, &runtime, &name).map_err(|error| unusable_store(&error))?;
    let lease = store
        .lease_build_worker(&outcome.build_id)
        .map_err(|error| unusable_store(&error))?;
    if announce {
        announce_store_wait(&path);
    }
    if store
        .select_named_if_unset(&name, lease.build_id())
        .map_err(|error| unusable_store(&error))?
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
        .map_err(|error| unusable_store(&error))
}

/// Installs the build at `source` as `name`. Another build that holds the name
/// loses it only when an older Ripht made it.
pub(crate) fn install_named(
    store: &BuildStore<Validator>,
    source: &Path,
    name: &BuildName,
) -> Result<BuildPublicationOutcome, Box<StoreError>> {
    // A build without a name is one `ripht clean` removes, so both go in together.
    let installed = store.install_release(source, Some(name)).map_err(Box::new);
    match installed {
        Err(error) if matches!(*error, BuildStoreError::BuildNameTaken { .. }) => {}
        installed => return installed,
    }
    let outcome = store.install_release(source, None).map_err(Box::new)?;
    match store.name_build(name, &outcome.build_id) {
        Err(BuildStoreError::BuildNameTaken { .. }) => {}
        named => return named.map(|()| outcome).map_err(Box::new),
    }
    let older = store
        .named_builds()?
        .remove(name)
        .filter(|held| {
            let made_by = MadeBy::read(&store.build_path(held));
            matches!(made_by, Ok(MadeBy::Older { .. }))
        })
        .ok_or_else(|| BuildStoreError::BuildNameTaken { name: name.clone() })?;
    store.replace_name(name, &older, &outcome.build_id)?;
    Ok(outcome)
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
    Ok(path_exists(&runtime)?.then_some(runtime))
}

pub(crate) fn verify(
    executable: &Path,
    runtime: &Path,
) -> Result<(String, PhpBuild), Box<Problem>> {
    let reinstall = "Reinstall Ripht from https://github.com/riphtstack/ripht/releases.";
    let bundle = PhpBuild::open(runtime).map_err(|error| {
        Box::new(
            Problem::reported(
                CliProblemCode::BundledPhpFailed,
                format!(
                    "Ripht could not verify the PHP build at '{}'. {reinstall}",
                    php_path(runtime).display()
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
            CliProblemCode::BundledPhpMismatch,
            format!(
                "The PHP build at '{}' belongs to a different executable. {reinstall}",
                php_path(runtime).display()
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

fn path_exists(path: &Path) -> Result<bool, Box<Problem>> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(failure(&error)),
    }
}

fn failure(error: &io::Error) -> Box<Problem> {
    Box::new(Problem::io(
        CliProblemCode::BundledPhpFailed,
        "Ripht could not set up its bundled PHP build.",
        error,
    ))
}

fn unusable_store(error: &StoreError) -> Box<Problem> {
    Box::new(Problem::store(error).with_code(CliProblemCode::BundledPhpFailed))
}
