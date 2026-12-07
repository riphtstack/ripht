use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use toml_edit::{InlineTable, Item, Table, Value, value};

use super::{lock_project, project_document, project_target, write_project_document};

const PROJECT_ENV: &str = "RIPHT_PHP_PROJECT";

pub(super) fn workspace(file: &Path) -> io::Result<Option<PathBuf>> {
    let Some(manifest) = file
        .ancestors()
        .skip(1)
        .map(|directory| directory.join("Cargo.toml"))
        .find(|path| path.is_file())
    else {
        return Ok(None);
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let result = Command::new(cargo)
        .args([
            "locate-project",
            "--workspace",
            "--message-format",
            "plain",
            "--offline",
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .map_err(|error| io::Error::other(format!("Cannot locate the Cargo workspace: {error}")))?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "Cannot locate the Cargo workspace: [cargo] {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    let workspace_manifest = Path::new(OsStr::from_bytes(result.stdout.trim_ascii_end()));
    let workspace = workspace_manifest
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            io::Error::other("Cargo did not report an absolute workspace manifest path")
        })?;
    Ok(Some(workspace.to_path_buf()))
}

pub(super) fn reference(file: &Path) -> io::Result<()> {
    let Some(workspace) = workspace(file)? else {
        return Ok(());
    };
    let cargo_dir = workspace.join(".cargo");
    fs::create_dir_all(&cargo_dir)?;
    let legacy = cargo_dir.join("config");
    let path = if legacy.try_exists()? {
        legacy
    } else {
        cargo_dir.join("config.toml")
    };
    let target = project_target(&path)?;
    let directory = lock_project(&target, true)?;
    let (mut config, permissions) = project_document(&target)?;
    let env = config
        .entry("env")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| io::Error::other("Cargo [env] must be a table"))?;
    let reference = file.strip_prefix(&workspace).unwrap_or(file);
    let reference = reference
        .to_str()
        .ok_or_else(|| io::Error::other("The Ripht project path must be UTF-8 for Cargo"))?;
    if let Some(existing) = env.get(PROJECT_ENV) {
        if let Some(existing) = existing.as_table_like()
            && existing.get("value").and_then(Item::as_str) == Some(reference)
            && existing.get("relative").and_then(Item::as_bool) == Some(true)
        {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "{} already sets {PROJECT_ENV}. This Cargo workspace can use one Ripht project file.",
            path.display()
        )));
    }

    let mut selection = InlineTable::new();
    selection.insert("value", Value::from(reference));
    selection.insert("relative", Value::from(true));
    env.insert(PROJECT_ENV, value(selection));
    write_project_document(&target, &config, permissions, &directory)
}
