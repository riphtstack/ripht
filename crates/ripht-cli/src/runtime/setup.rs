use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use ripht::advanced::build::BuildStore;
use ripht::build::BuildName;
use ripht::execution::PHP_VERSION;
use serde::Serialize;
use tempfile::NamedTempFile;

use super::{StoreError, Validator, load_bundle, store_failure};
use crate::bundled::{executable_digest, verify};
use crate::host_commands::{home_problem, ripht_home};
use crate::problem::Problem;
use crate::{emit_json_response, render_problem, write_stdout};

pub(super) fn install(
    source: &Path,
    bin: Option<&Path>,
    json: bool,
    replace_existing: bool,
) -> Result<(), Box<dyn Error>> {
    let launcher = source.join("bin/ripht");
    let runtime = source.join("runtime");
    let (digest, release) = verify(&launcher, &runtime)
        .map_err(|problem| render_problem(json, "setup", Some("inputs"), *problem))?;
    let home = ripht_home()
        .and_then(|home| home.ok_or_else(|| io::Error::other("Set RIPHT_HOME.")))
        .map_err(|error| render_problem(json, "setup", Some("config"), home_problem(&error)))?;
    let bin = bin.map_or_else(|| home.join("bin"), Path::to_path_buf);
    let directory = std::path::absolute(&bin).map_err(|error| file_problem(json, &bin, &error))?;
    fs::create_dir_all(&directory).map_err(|error| file_problem(json, &directory, &error))?;
    let lock_path = directory.join(".ripht-setup.lock");
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| file_problem(json, &lock_path, &error))?;
    lock.lock()
        .map_err(|error| file_problem(json, &lock_path, &error))?;

    let destination = directory.join("ripht");
    let previous = installed_launcher(&destination)
        .map_err(|error| file_problem(json, &destination, &error))?;
    let pending = if previous.as_deref() == Some(&digest) {
        None
    } else {
        Some(
            stage_launcher(&launcher, &directory, &digest)
                .map_err(|error| file_problem(json, &destination, &error))?,
        )
    };

    let store_error = |error: StoreError| store_failure(json, "setup", &error);
    let validator: Validator = load_bundle;
    let store = BuildStore::open(home.join("builds"), validator).map_err(store_error)?;
    let name = BuildName::parse(PHP_VERSION).expect("PHP version is a valid build name");
    let (lease, replaced, kept_existing) = match store.acquire_named(&name) {
        Ok(existing) => {
            let older_schema = super::made_by_older_ripht(existing.path()).is_some();
            let existing_build = ripht::PhpBuild::open(existing.path());
            let already_installed = existing_build
                .as_ref()
                .is_ok_and(|build| build.metadata() == release.metadata());
            let replaces_launcher = !already_installed
                && previous.as_ref().is_some_and(|previous| {
                    existing_build
                        .as_ref()
                        .is_ok_and(|build| build.metadata().artifact_digests().worker() == previous)
                });
            if !already_installed && (replace_existing || older_schema || replaces_launcher) {
                let outcome = store.install(&runtime, None).map_err(store_error)?;
                store
                    .replace_name(&name, existing.build_id(), &outcome.build_id)
                    .map_err(store_error)?;
                (
                    store.lease_named_worker(&name).map_err(store_error)?,
                    true,
                    false,
                )
            } else {
                (existing, false, !already_installed)
            }
        }
        Err(StoreError::BuildNotFound { .. }) => {
            match store.install_named(&runtime, &name) {
                Ok(_) | Err(StoreError::BuildNameTaken { .. }) => {}
                Err(error) => return Err(store_error(error)),
            }
            (
                store.lease_named_worker(&name).map_err(store_error)?,
                false,
                false,
            )
        }
        Err(error) => return Err(store_error(error)),
    };

    if let Some(launcher) = pending {
        launcher
            .persist(&destination)
            .map_err(|error| file_problem(json, &destination, &error.error))?;
    }
    let php = directory.join("php");
    let managed_php =
        ensure_php_link(&php, &destination).map_err(|error| file_problem(json, &php, &error))?;
    let selected = store
        .select_named_if_unset(&name, lease.build_id())
        .map_err(store_error)?;
    if json {
        emit_json_response(
            "setup",
            true,
            Some(&Installation {
                launcher: destination,
                php,
                managed_php,
                selected,
                replaced,
                kept_existing,
            }),
            None,
        )?;
    } else {
        write_stdout(|stdout| {
            writeln!(stdout, "Ripht is installed at '{}'.", destination.display())?;
            if replaced {
                writeln!(
                    stdout,
                    "PHP {name} now uses the build that came with this Ripht."
                )?;
            }
            if kept_existing {
                writeln!(
                    stdout,
                    "PHP {name} is already installed. To replace it with this release, run `ripht setup --from <release-dir> --replace-existing`."
                )?;
            }
            if !managed_php {
                writeln!(
                    stdout,
                    "'{}' already runs another PHP. Use 'ripht run' for PHP managed by Ripht.",
                    php.display()
                )?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Installation {
    launcher: PathBuf,
    php: PathBuf,
    managed_php: bool,
    selected: bool,
    replaced: bool,
    kept_existing: bool,
}

fn installed_launcher(destination: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if !metadata.is_file() => {
            Err(io::Error::other("The destination is not a regular file."))
        }
        Ok(metadata) if metadata.permissions().mode() & 0o111 != 0 => {
            executable_digest(destination).map(Some)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn stage_launcher(source: &Path, directory: &Path, digest: &str) -> io::Result<NamedTempFile> {
    let mut staged = NamedTempFile::new_in(directory)?;
    io::copy(&mut fs::File::open(source)?, staged.as_file_mut())?;
    if executable_digest(staged.path())? != digest {
        return Err(io::Error::other(
            "The Ripht executable changed while installing.",
        ));
    }
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn ensure_php_link(link: &Path, launcher: &Path) -> io::Result<bool> {
    match symlink("ripht", link) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let managed = fs::symlink_metadata(link)?.is_symlink()
                && fs::canonicalize(link).ok() == Some(launcher.canonicalize()?);
            Ok(managed)
        }
        Err(error) => Err(error),
    }
}

fn file_problem(json: bool, path: &Path, error: &io::Error) -> Box<dyn Error> {
    render_problem(
        json,
        "setup",
        Some("link"),
        Problem::io(
            "link_failed",
            format!("Ripht couldn't set up '{}'.", path.display()),
            error,
        ),
    )
}
