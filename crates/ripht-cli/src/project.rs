//! Reading, locking, and atomically updating a project's `ripht.toml` and
//! companion Cargo configuration written by `ripht use`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Value};

pub(crate) mod cargo;
mod edit;

/// Finds the `ripht.toml` that pins this project's PHP build: the active
/// config file if one was found, or `ripht.toml` beside the nearest
/// `composer.json` or `Cargo.toml` up to the user's home directory.
pub(crate) fn project_file(config: &ripht::Config) -> Option<PathBuf> {
    if let Some(path) = config.config_file() {
        return Some(dunce::simplified(path).to_path_buf());
    }
    let root = dunce::simplified(config.app_root());
    let home = crate::locations::home_dir().and_then(|home| dunce::canonicalize(home).ok());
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

/// Acquires an advisory lock on `path`'s parent directory (`write = true` for
/// exclusive, `false` for shared) until the returned file handle is dropped.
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

/// Acquires a lock for `path` using a lock file under `RIPHT_HOME/locks/` so
/// mandatory Windows locks never block Cargo from reading the config file.
#[cfg(windows)]
pub(crate) fn lock_project(path: &Path, write: bool) -> io::Result<File> {
    use sha2::{Digest, Sha256};

    let locks = crate::locations::ripht_home()?.join("locks");
    fs::create_dir_all(&locks)?;
    // The directory exists before the settings file does, so every writer names it alike.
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

/// The text of the settings file at `path` and its permissions. A missing file
/// is empty.
pub(crate) fn settings_text(path: &Path) -> io::Result<(String, Option<fs::Permissions>)> {
    match File::open(path) {
        Ok(mut file) => {
            let permissions = file.metadata()?.permissions();
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok((text, Some(permissions)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((String::new(), None)),
        Err(error) => Err(error),
    }
}

/// Reads `[php] build` from the text of a `ripht.toml`.
pub(crate) fn pinned_build(text: &str) -> io::Result<Option<String>> {
    let config = text.parse::<DocumentMut>().map_err(io::Error::other)?;
    Ok(config
        .get("php")
        .and_then(|php| php.get("build"))
        .and_then(Item::as_str)
        .map(str::to_owned))
}

/// Writes `[php] build = <name>` into `file` atomically under a project lock.
pub(crate) fn set_project_build(file: &Path, name: &str) -> io::Result<()> {
    let target = project_target(file)?;
    let lock = lock_project(&target, true)?;
    let (text, permissions) = settings_text(&target)?;
    if pinned_build(&text)?.as_deref() == Some(name) {
        return Ok(());
    }
    let build = Value::from(name).to_string();
    let edited = edit::set_value(&text, &["php"], "build", &build)?;
    write_settings(&target, &edited, permissions, &lock)
}

/// Reads `[php] build` from `file` under a shared project lock.
#[cfg(any(windows, test))]
pub(crate) fn project_build(file: &Path) -> io::Result<Option<String>> {
    let target = project_target(file)?;
    let _lock = lock_project(&target, false)?;
    pinned_build(&settings_text(&target)?.0)
}

fn write_settings(
    target: &Path,
    text: &str,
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
    stage.write_all(text.as_bytes())?;
    stage.as_file().sync_all()?;
    crate::replace::persist(stage, target)?;
    crate::replace::sync_directory(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selecting_a_build_changes_only_its_value() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("ripht.toml");
        let cases = [
            (
                "# app\n\n[php]\n# pinned\nbuild = \"8.4.29\" # why\n",
                "# app\n\n[php]\n# pinned\nbuild = \"8.5.14\" # why\n",
            ),
            (
                "[php]\r\nbuild   =   '8.4.29'\r\n\r\n# last\r\n",
                "[php]\r\nbuild   =   \"8.5.14\"\r\n\r\n# last\r\n",
            ),
            ("[php]\nbuild = '8.5.14'", "[php]\nbuild = '8.5.14'"),
            (
                "\u{feff}php.build = \"8.4.29\"\n",
                "\u{feff}php.build = \"8.5.14\"\n",
            ),
            (
                "php = { build = \"8.4.29\" } # why",
                "php = { build = \"8.5.14\" } # why",
            ),
            ("", "[php]\nbuild = \"8.5.14\"\n"),
            ("# app\n", "# app\n\n[php]\nbuild = \"8.5.14\"\n"),
            (
                "[serve]\r\nworkers = 2\r\n# more",
                "[serve]\r\nworkers = 2\r\n# more\r\n\r\n[php]\r\nbuild = \"8.5.14\"\r\n",
            ),
            (
                "[php.ini]\nopcache.enable = \"1\"\nmemory_limit = \"1G\"\nopcache.jit = \"off\"\n",
                "[php.ini]\nopcache.enable = \"1\"\nmemory_limit = \"1G\"\nopcache.jit = \"off\"\n\n[php]\nbuild = \"8.5.14\"\n",
            ),
            (
                "[php] # PHP\n# later\n\n[serve]\n",
                "[php] # PHP\nbuild = \"8.5.14\"\n# later\n\n[serve]\n",
            ),
            (
                "[php]\nini.memory_limit = \"1G\" # why",
                "[php]\nini.memory_limit = \"1G\" # why\nbuild = \"8.5.14\"\n",
            ),
            (
                "# app\nphp.ini.memory_limit = \"1G\"\n",
                "# app\nphp.ini.memory_limit = \"1G\"\nphp.build = \"8.5.14\"\n",
            ),
            (
                "php = { ini = { memory_limit = \"1G\" } } # why\n",
                "php = { ini = { memory_limit = \"1G\" }, build = \"8.5.14\" } # why\n",
            ),
            ("php = {}\n", "php = {build = \"8.5.14\"}\n"),
        ];

        for (written, expected) in cases {
            fs::write(&file, written).unwrap();
            set_project_build(&file, "8.5.14").unwrap();

            assert_eq!(fs::read_to_string(&file).unwrap(), expected);
            assert_eq!(project_build(&file).unwrap().as_deref(), Some("8.5.14"));
        }
    }
}
