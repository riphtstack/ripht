use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ripht::PhpBuild;
use ripht::RiphtConfig;
use ripht::advanced::build::{BuildLease, BuildStore, BuildStoreError};
use ripht::build::BuildName;
use sha2::{Digest, Sha256};

use crate::host_commands::runtime_store_path_if_available;
use crate::problem::Problem;

pub(crate) fn install(
    executable: &Path,
    config: &RiphtConfig,
    announce: bool,
) -> Result<Option<BuildLease>, Box<Problem>> {
    let Some(runtime) = locate(executable)? else {
        return Ok(None);
    };
    let Some(path) = runtime_store_path_if_available(config).map_err(|error| failure(&error))?
    else {
        return Ok(None);
    };
    if present(&path.join("current"))? {
        return Ok(None);
    }

    let store = BuildStore::open(&path, |path: &Path| PhpBuild::open(path).map(drop))
        .map_err(|error| failure(&error))?;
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
            crate::runtime::replace_older_build(&store, &name, lease.build_id())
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
