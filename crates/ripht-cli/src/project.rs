//! The project's `ripht.toml` and the Cargo settings `ripht use` writes beside it.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Table, value};

pub(crate) mod cargo;

/// The settings file that pins this project's PHP build: the configuration file in
/// use, or `ripht.toml` beside the nearest `composer.json` or `Cargo.toml` at or
/// below the home directory.
pub(crate) fn project_file(config: &ripht::RiphtConfig) -> Option<PathBuf> {
    if let Some(path) = config.config_file() {
        return Some(dunce::simplified(path).to_path_buf());
    }
    let root = dunce::simplified(config.app_root());
    let home = std::env::home_dir().and_then(|home| dunce::canonicalize(home).ok());
    let boundary = home
        .as_deref()
        .filter(|home| root.starts_with(home))
        .unwrap_or(root);
    for directory in root.ancestors() {
        if directory.join("composer.json").is_file() || directory.join("Cargo.toml").is_file() {
            return Some(directory.join("ripht.toml"));
        }
        if directory == boundary {
            break;
        }
    }
    None
}

pub(crate) fn project_target(file: &Path) -> io::Result<PathBuf> {
    match dunce::canonicalize(file) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !file.is_symlink() => {
            Ok(file.to_path_buf())
        }
        Err(error) => Err(error),
    }
}

/// Locks the settings at `path` against other `ripht` commands until the returned
/// file is dropped: exclusively to write them, shared to read them.
#[cfg(unix)]
pub(crate) fn lock_project(path: &Path, write: bool) -> io::Result<File> {
    let directory = File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("the file has no parent directory"))?,
    )?;
    if write {
        directory.lock()?;
    } else {
        directory.lock_shared()?;
    }
    Ok(directory)
}

/// Locks the settings at `path` against other `ripht` commands until the returned
/// file is dropped: exclusively to write them, shared to read them. Windows locks
/// are mandatory, so the lock is a file under Ripht's home, never the settings
/// Cargo reads.
#[cfg(windows)]
pub(crate) fn lock_project(path: &Path, write: bool) -> io::Result<File> {
    use sha2::{Digest, Sha256};

    let home = crate::locations::ripht_home()?
        .ok_or_else(|| io::Error::other("Cannot find your home directory. Set RIPHT_HOME."))?;
    let locks = home.join("locks");
    fs::create_dir_all(&locks)?;
    // The folder exists before the settings file does, so every writer names it alike.
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("the file has no parent directory"))?;
    let named = dunce::canonicalize(parent)?.join(path.file_name().unwrap_or_default());
    let key = Sha256::digest(named.as_os_str().as_encoded_bytes());
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(locks.join(format!("{key:x}")))?;
    if write {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    Ok(lock)
}

pub(crate) fn project_document(path: &Path) -> io::Result<(DocumentMut, Option<fs::Permissions>)> {
    match File::open(path) {
        Ok(mut file) => {
            let permissions = file.metadata()?.permissions();
            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            let config = contents.parse::<DocumentMut>().map_err(io::Error::other)?;
            Ok((config, Some(permissions)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((DocumentMut::new(), None)),
        Err(error) => Err(error),
    }
}

/// Pins `name` as the project's PHP build in `[php] build`.
pub(crate) fn set_project_build(file: &Path, name: &str) -> io::Result<()> {
    let target = project_target(file)?;
    let lock = lock_project(&target, true)?;
    let (mut config, permissions) = project_document(&target)?;
    let php = config
        .entry("php")
        .or_insert_with(|| Item::Table(Table::new()));
    let php = php
        .as_table_like_mut()
        .ok_or_else(|| io::Error::other("[php] must be a table"))?;
    if php.get("build").and_then(Item::as_str) == Some(name) {
        return Ok(());
    }
    php.insert("build", value(name));
    write_project_document(&target, &config, permissions, &lock)
}

/// The project's pinned PHP build, from `[php] build`.
#[cfg(any(windows, test))]
pub(crate) fn project_build(file: &Path) -> io::Result<Option<String>> {
    let target = project_target(file)?;
    let _lock = lock_project(&target, false)?;
    let (config, _) = project_document(&target)?;
    Ok(config
        .get("php")
        .and_then(Item::as_table_like)
        .and_then(|php| php.get("build"))
        .and_then(Item::as_str)
        .map(str::to_owned))
}

fn write_project_document(
    target: &Path,
    config: &DocumentMut,
    permissions: Option<fs::Permissions>,
    lock: &File,
) -> io::Result<()> {
    let parent = target
        .parent()
        .expect("a locked configuration has a parent directory");
    let mut stage = NamedTempFile::new_in(parent)?;
    if let Some(permissions) = permissions {
        stage.as_file().set_permissions(permissions)?;
    }
    write!(stage, "{config}")?;
    stage.as_file().sync_all()?;
    crate::replace::persist(stage, target)?;
    crate::replace::sync_directory(lock)
}
