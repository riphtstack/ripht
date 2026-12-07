use std::env;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::{
    NAMES_FILE, RECORD_BYTE_LIMIT, RuntimeBuildName, RuntimeGenerationId,
    SELECTION_FILE, parse_build_names, parse_build_selection,
    resolve_build_name,
};
use toml_edit::{DocumentMut, Item};

pub(super) const BUILD_ENV: &str = "RIPHT_PHP_BUILD";
pub(super) const PROJECT_ENV: &str = "RIPHT_PHP_PROJECT";
pub(super) const STORE_ENV: &str = "RIPHT_RUNTIME_STORE";
pub(super) const HOME_ENV: &str = "RIPHT_HOME";

pub(super) fn prefix(home: Option<&Path>) -> io::Result<Option<PathBuf>> {
    let project = env::var_os(PROJECT_ENV)
        .map(|value| absolute_path(PROJECT_ENV, value.into()))
        .transpose()?;
    let config = match &project {
        Some(path) => read_document(path)?,
        None => None,
    };
    let from_env = env::var_os(BUILD_ENV);
    let build = match (from_env.as_deref(), &config) {
        (Some(value), _) => Some(
            value
                .to_str()
                .ok_or_else(|| invalid("RIPHT_PHP_BUILD must be UTF-8"))?,
        ),
        (None, Some(config)) => project_setting(config, "php", "build")?,
        (None, None) => None,
    };
    if build == Some("builtin") {
        return Err(invalid("'builtin' is only available when running Ripht"));
    }
    let store = store_path(project.as_deref(), config.as_ref(), home)?;
    let Some(store) = store else {
        return if build.is_none() {
            Ok(None)
        } else {
            Err(invalid(
                "Cannot find your PHP builds. Set RIPHT_HOME to an absolute directory.",
            ))
        };
    };

    let generation = if let Some(build) = build {
        if let Ok(id) = RuntimeGenerationId::parse(build) {
            id
        } else {
            let name = RuntimeBuildName::parse(build).map_err(invalid)?;
            let path = store.join(NAMES_FILE);
            let names = read_document(&path)?
                .as_ref()
                .map(parse_build_names)
                .transpose()
                .map_err(|error| at_path(&path, error))?
                .unwrap_or_default();
            let (_, id) =
                resolve_build_name(&names, &name).ok_or_else(|| {
                    invalid(format!(
                        "PHP build '{name}' is not installed in {}.",
                        store.display()
                    ))
                })?;
            id.clone()
        }
    } else {
        let path = store.join(SELECTION_FILE);
        let Some(doc) = read_document(&path)? else {
            return Ok(None);
        };
        parse_build_selection(&doc)
            .map_err(|error| at_path(&path, error))?
            .generation
    };
    Ok(Some(
        store
            .join("generations")
            .join(generation.as_str())
            .join("prefix"),
    ))
}

fn store_path(
    project: Option<&Path>,
    config: Option<&DocumentMut>,
    home: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    if let Some(value) = env::var_os(STORE_ENV) {
        return absolute_path(STORE_ENV, value.into()).map(Some);
    }
    if let Some(config) = config
        && let Some(value) = project_setting(config, "runtime", "store")?
    {
        let parent = project
            .and_then(Path::parent)
            .expect("project configuration has a parent");
        return Ok(Some(parent.join(value)));
    }
    let root = env::var_os(HOME_ENV)
        .filter(|value| !value.is_empty())
        .map(|value| absolute_path(HOME_ENV, value.into()))
        .transpose()?
        .or_else(|| home.map(|path| path.join(".ripht")));
    Ok(root.map(|root| root.join("builds")))
}

fn absolute_path(variable: &str, path: PathBuf) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(invalid(format!(
            "{variable} must be an absolute path for Cargo."
        )))
    }
}

fn project_setting<'a>(
    config: &'a DocumentMut,
    section: &str,
    key: &str,
) -> io::Result<Option<&'a str>> {
    let Some(section_item) = config.get(section) else {
        return Ok(None);
    };
    let table = section_item
        .as_table()
        .ok_or_else(|| invalid(format!("[{section}] must be a table")))?;
    table
        .get(key)
        .map(|item: &Item| {
            item.as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    invalid(format!(
                        "[{section}] {key} must be a nonempty string"
                    ))
                })
        })
        .transpose()
}

fn read_document(path: &Path) -> io::Result<Option<DocumentMut>> {
    println!("cargo:rerun-if-changed={}", path.display());

    let result = (|| {
        match path.metadata() {
            Ok(metadata) if !metadata.is_file() => {
                return Err(invalid("expected a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let mut contents = String::new();
        File::open(path)?
            .take(RECORD_BYTE_LIMIT + 1)
            .read_to_string(&mut contents)?;
        if contents.len() as u64 > RECORD_BYTE_LIMIT {
            return Err(invalid("PHP selection file exceeds the size limit"));
        }
        Ok(Some(
            contents
                .parse()
                .map_err(invalid)?,
        ))
    })();
    result.map_err(|error| at_path(path, error))
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn invalid(error: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
