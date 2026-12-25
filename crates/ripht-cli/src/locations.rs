//! Where Ripht keeps its home and PHP builds, and the settings that choose them.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use ripht::RiphtConfig;
use ripht::config::{ConfigBuilder, ConfigKey, ConfigOverrides, ConfigSource};

use crate::problem::Problem;

pub(crate) fn resolve_php_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<RiphtConfig, Box<dyn Error>> {
    Ok(config_builder(app_root, config_file)?
        .cli(overrides)
        .build_php_selection()?)
}

pub(crate) fn config_builder(
    app_root: &Path,
    config_file: Option<&Path>,
) -> io::Result<ConfigBuilder> {
    let invocation_dir = std::env::current_dir()?;
    Ok(ConfigBuilder::new(app_root, invocation_dir)
        .discover_ancestor_config(std::env::home_dir())
        .config_file(config_file.map(Path::to_path_buf))
        .environment(std::env::vars_os()))
}

pub(crate) fn runtime_store_path(config: &RiphtConfig) -> io::Result<PathBuf> {
    runtime_store_path_if_available(config)?
        .ok_or_else(|| io::Error::other("Cannot find your home directory. Set RIPHT_HOME."))
}

pub(crate) fn runtime_store_path_if_available(config: &RiphtConfig) -> io::Result<Option<PathBuf>> {
    if uses_global_runtime_store(config) {
        global_runtime_store_path()
    } else {
        Ok(Some(config.runtime_store_path().to_path_buf()))
    }
}

/// The directory under `RIPHT_HOME` that `ripht setup --from` publishes into.
/// On Windows it stands apart from `builds`, which holds the PHP prefixes
/// `ripht use` installs for Cargo.
pub(crate) const SERVED_STORE_DIR: &str = if cfg!(windows) { "runtimes" } else { "builds" };

/// The store `ripht serve`, `ripht doctor` and `ripht ext` run PHP builds from.
pub(crate) fn served_store_path(config: &RiphtConfig) -> io::Result<PathBuf> {
    served_store_path_if_available(config)?
        .ok_or_else(|| io::Error::other("Cannot find your home directory. Set RIPHT_HOME."))
}

/// As [`served_store_path`], or `None` when no home directory is known. On
/// Windows only `RIPHT_HOME` moves it; elsewhere it is the runtime store.
pub(crate) fn served_store_path_if_available(config: &RiphtConfig) -> io::Result<Option<PathBuf>> {
    if cfg!(windows) {
        Ok(ripht_home()?.map(|home| home.join(SERVED_STORE_DIR)))
    } else {
        runtime_store_path_if_available(config)
    }
}

pub(crate) fn uses_global_runtime_store(config: &RiphtConfig) -> bool {
    matches!(
        config.origin(ConfigKey::BuildStore).winner().source,
        ConfigSource::Default | ConfigSource::Environment
    )
}

pub(crate) fn global_runtime_store_path() -> io::Result<Option<PathBuf>> {
    use ripht_runtime_manifest::cargo_selection::{STORE_ENV, absolute_path};

    if let Some(value) = std::env::var_os(STORE_ENV) {
        return absolute_path(STORE_ENV, value.into()).map(Some);
    }
    Ok(ripht_home()?.map(|home| home.join("builds")))
}

pub(crate) fn ripht_home() -> io::Result<Option<PathBuf>> {
    use ripht_runtime_manifest::cargo_selection::{HOME_ENV, absolute_path};

    match std::env::var_os(HOME_ENV).filter(|value| !value.is_empty()) {
        Some(value) => absolute_path(HOME_ENV, value.into()).map(Some),
        None => Ok(std::env::home_dir().map(|home| home.join(".ripht"))),
    }
}

pub(crate) fn home_problem(error: &io::Error) -> Problem {
    let message = if error.kind() == io::ErrorKind::InvalidInput {
        error.to_string()
    } else {
        "Ripht couldn't find your PHP builds. Set RIPHT_HOME to an absolute directory you can use."
            .to_owned()
    };
    Problem::reported("php_home_unavailable", message).debug(error)
}

pub(crate) fn settings_problem(error: &(dyn Error + 'static)) -> Problem {
    if let Some(problem) = Problem::from_library(error) {
        return problem;
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return Problem::io(
            "config_directory_unavailable",
            "Ripht couldn't open the working directory.",
            error,
        );
    }
    Problem::reported(
        "config_invalid",
        "Ripht couldn't read the project settings.",
    )
    .debug(error)
}
