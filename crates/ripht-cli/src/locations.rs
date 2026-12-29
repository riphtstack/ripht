//! Resolves `RIPHT_HOME`, PHP build store paths, and project `ripht.toml`
//! configuration loading.
//!
//! Defaults to `~/.ripht` (or `$RIPHT_HOME`) with installed PHP builds under
//! `builds/` (`runtimes/` for served Windows release builds so they stay
//! separate from Cargo link prefixes).

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use ripht::Config;
use ripht::config::{ConfigBuilder, ConfigKey, ConfigOverrides, ConfigSource};

use crate::problem::{CliProblemCode, Problem};

pub(crate) fn resolve_php_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<Config, Box<dyn Error>> {
    Ok(
        config_builder(app_root, std::env::current_dir()?, config_file)
            .cli(overrides)
            .build_php_selection()?,
    )
}

pub(crate) fn config_builder(
    app_root: &Path,
    invocation_dir: PathBuf,
    config_file: Option<&Path>,
) -> ConfigBuilder {
    ConfigBuilder::new(app_root, invocation_dir)
        .discover_ancestor_config(home_dir())
        .config_file(config_file.map(Path::to_path_buf))
        .environment(std::env::vars_os())
}

pub(crate) fn build_store_path(config: &Config) -> io::Result<PathBuf> {
    build_store_path_if_available(config)?.ok_or_else(missing_home)
}

pub(crate) fn build_store_path_if_available(config: &Config) -> io::Result<Option<PathBuf>> {
    if uses_global_build_store(config) {
        global_build_store_path_if_available()
    } else {
        Ok(config.build_store().map(Path::to_path_buf))
    }
}

/// Subdirectory under `RIPHT_HOME` that `ripht setup --from` installs into.
///
/// On Windows this is `runtimes` so served release builds stay separate from
/// `builds`, which holds the PHP prefixes `ripht use` installs for Cargo.
pub(crate) const SERVED_STORE_DIR: &str = if cfg!(windows) { "runtimes" } else { "builds" };

/// Returns the build store directory used by `ripht serve`, `ripht doctor`,
/// and `ripht ext`, failing if no home directory can be resolved.
pub(crate) fn served_store_path(config: &Config) -> io::Result<PathBuf> {
    served_store_path_if_available(config)?.ok_or_else(missing_home)
}

/// Same as [`served_store_path`], returning `Ok(None)` when no home directory
/// is available.
///
/// On Windows only `RIPHT_HOME` relocates this directory; on macOS and Linux
/// it follows the configured build store.
pub(crate) fn served_store_path_if_available(config: &Config) -> io::Result<Option<PathBuf>> {
    if cfg!(windows) {
        Ok(ripht_home_if_available()?.map(|home| home.join(SERVED_STORE_DIR)))
    } else {
        build_store_path_if_available(config)
    }
}

/// Where a command without `--build-store` looks for the builds of `config`,
/// when that is not the store of `config`.
pub(crate) fn store_without_option(config: &Config) -> Option<PathBuf> {
    let config_file = config.config_file();
    let default = ConfigOverrides::default();
    let elsewhere = resolve_php_config(config.app_root(), config_file, default).ok()?;
    let elsewhere = build_store_path_if_available(&elsewhere).ok()??;

    (Some(elsewhere.as_path()) != config.build_store()).then_some(elsewhere)
}

pub(crate) fn uses_global_build_store(config: &Config) -> bool {
    matches!(
        config.origin(ConfigKey::BuildStore).winner().source,
        ConfigSource::Default | ConfigSource::Environment
    )
}

pub(crate) fn global_build_store_path() -> io::Result<PathBuf> {
    global_build_store_path_if_available()?.ok_or_else(missing_home)
}

fn global_build_store_path_if_available() -> io::Result<Option<PathBuf>> {
    use ripht_runtime_manifest::cargo_selection::{STORE_ENV, absolute_path};

    if let Some(value) = std::env::var_os(STORE_ENV) {
        return absolute_path(STORE_ENV, value.into()).map(Some);
    }
    Ok(ripht_home_if_available()?.map(|home| home.join("builds")))
}

pub(crate) fn ripht_home() -> io::Result<PathBuf> {
    ripht_home_if_available()?.ok_or_else(missing_home)
}

pub(crate) fn ripht_home_if_available() -> io::Result<Option<PathBuf>> {
    use ripht_runtime_manifest::cargo_selection::{HOME_ENV, absolute_path};

    match std::env::var_os(HOME_ENV).filter(|value| !value.is_empty()) {
        Some(value) => absolute_path(HOME_ENV, value.into()).map(Some),
        None => Ok(home_dir().map(|home| home.join(".ripht"))),
    }
}

/// The user's home directory. One without an absolute path is none, since it
/// would be another directory wherever the command runs.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| home.is_absolute())
}

/// Whether `path` is a file somebody may run. On Windows, every file is.
pub(crate) fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// The error of a command that needs the home directory when there is none.
pub(crate) fn missing_home() -> io::Error {
    io::Error::other("Ripht cannot find your home directory. Set RIPHT_HOME to an absolute path.")
}

/// Reports why the home directory or a store in it has no path.
pub(crate) fn home_problem(error: &io::Error) -> Problem {
    Problem::reported(CliProblemCode::PhpHomeUnavailable, error.to_string())
}

pub(crate) fn settings_problem(error: &(dyn Error + 'static)) -> Problem {
    if let Some(problem) = Problem::from_library(error) {
        return problem;
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return Problem::io(
            CliProblemCode::ConfigDirectoryUnavailable,
            "Ripht could not open the working directory.",
            error,
        );
    }
    Problem::reported(
        CliProblemCode::ConfigInvalid,
        "Ripht could not read the project settings.",
    )
    .debug(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_home_names_the_variable_that_sets_it() {
        let problem = home_problem(&missing_home());

        assert_eq!(problem.code(), "php_home_unavailable");
        assert_eq!(
            problem.log_message(),
            "Ripht cannot find your home directory. Set RIPHT_HOME to an absolute path."
        );
    }
}
