use std::error::Error;
use std::fs;
use std::io;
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
use crate::{emit_json_response, render_problem};

pub(super) fn install(source: &Path, bin: Option<&Path>, json: bool) -> Result<(), Box<dyn Error>> {
    let launcher = source.join("bin/ripht");
    let runtime = source.join("runtime");
    let digest = verify(&launcher, &runtime)
        .map_err(|problem| render_problem(json, "setup", Some("inputs"), *problem))?;
    let home = ripht_home()
        .and_then(|home| home.ok_or_else(|| io::Error::other("Set RIPHT_HOME.")))
        .map_err(|error| render_problem(json, "setup", Some("config"), home_problem(&error)))?;
    let bin = bin.map_or_else(|| home.join("bin"), Path::to_path_buf);
    let directory = std::path::absolute(&bin).map_err(|error| file_problem(json, &bin, &error))?;
    fs::create_dir_all(&directory).map_err(|error| file_problem(json, &directory, &error))?;
    let destination = directory.join("ripht");
    let pending = stage_launcher(&launcher, &destination, &directory, &digest)
        .map_err(|error| file_problem(json, &destination, &error))?;

    let store_error = |error: StoreError| store_failure(json, "setup", &error);
    let validator: Validator = load_bundle;
    let store = BuildStore::open(home.join("builds"), validator).map_err(store_error)?;
    let name = BuildName::parse(PHP_VERSION).expect("PHP version is a valid build name");
    let (lease, replaced) = match store.lease_named_worker(&name) {
        Ok(older) if super::made_by_older_ripht(older.path()).is_some() => {
            let held = older.build_id().clone();
            drop(older);
            let outcome = store.install(&runtime, None).map_err(store_error)?;
            store
                .replace_name(&name, &held, &outcome.build_id)
                .map_err(store_error)?;
            (store.lease_named_worker(&name).map_err(store_error)?, true)
        }
        Ok(lease) => (lease, false),
        Err(StoreError::BuildNotFound { .. }) => {
            match store.install_named(&runtime, &name) {
                Ok(_) | Err(StoreError::BuildNameTaken { .. }) => {}
                Err(error) => return Err(store_error(error)),
            }
            (store.lease_named_worker(&name).map_err(store_error)?, false)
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
            }),
            None,
        )?;
    } else {
        println!("Ripht is installed at '{}'.", destination.display());
        if replaced {
            println!(
                "PHP {name} made by an older Ripht was replaced with the one that came with this \
                 Ripht."
            );
        }
        if !managed_php {
            println!(
                "'{}' already runs another PHP. Use 'ripht run' for PHP managed by Ripht.",
                php.display()
            );
        }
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
}

fn stage_launcher(
    source: &Path,
    destination: &Path,
    directory: &Path,
    digest: &str,
) -> io::Result<Option<NamedTempFile>> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other("The destination is not a regular file."));
        }
        Ok(metadata)
            if metadata.permissions().mode() & 0o111 != 0
                && executable_digest(destination)? == digest =>
        {
            return Ok(None);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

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
    Ok(Some(staged))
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
