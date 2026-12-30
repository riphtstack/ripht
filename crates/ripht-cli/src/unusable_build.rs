//! A PHP build that a command asked for and Ripht cannot use, and what to do
//! about it.
//!
//! Every command named here is written for the settings file and the build
//! store of the refused command, so that command runs once it has finished.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use ripht::advanced::build::{BuildPublicationStoreError, BuildStoreError};
use ripht::advanced::execution::php_path;
use ripht::config::{ConfigKey, ConfigOverrides, ConfigSource, PhpSelection};
use ripht::{Config, PhpBuildError, execution::PHP_VERSION};

use crate::host::php_build_problem;
use crate::locations::{resolve_php_config, uses_global_build_store};
use crate::made_by::{MadeBy, php_branch};
use crate::problem::{CliProblemCode, Problem, printable};
use crate::release::RequestedPhp;

/// Why Ripht cannot use a PHP build.
#[derive(Debug)]
pub(crate) enum UnusableBuild {
    NotInstalled {
        store: PathBuf,
    },
    MadeByOlderRipht {
        php_version: String,
    },
    MadeByNewerRipht {
        php_version: String,
    },
    /// Files of the build are missing or changed.
    Damaged(Box<Problem>),
    /// The build is not at fault, so another one does not help.
    Unavailable(Box<Problem>),
}

impl UnusableBuild {
    /// Why the build store at `store` did not hand out a build.
    pub(crate) fn from_store<E: Error + 'static>(store: &Path, error: &BuildStoreError<E>) -> Self {
        let is_build_file =
            |path: &Path| path.starts_with(store.join(ripht_runtime_manifest::builds_by_id(store)));
        let problem = Problem::store(error);
        match error {
            BuildStoreError::BuildNotFound { .. } => Self::NotInstalled {
                store: store.to_path_buf(),
            },
            BuildStoreError::BuildMissing { .. } => {
                Self::Damaged(Box::new(problem.saying("Its files are missing.")))
            }
            BuildStoreError::BuildNotReady { .. } => {
                Self::Damaged(Box::new(problem.saying("Its files have changed.")))
            }
            BuildStoreError::Identity { path, .. }
            | BuildStoreError::Validation { path, .. }
            | BuildStoreError::Storage(BuildPublicationStoreError::UnsafePath { path, .. })
                if is_build_file(path) =>
            {
                Self::Damaged(Box::new(problem.saying("Its files have changed.")))
            }
            BuildStoreError::Storage(BuildPublicationStoreError::Io { path, source, .. })
                if is_build_file(path) && source.kind() == io::ErrorKind::NotFound =>
            {
                Self::Damaged(Box::new(problem))
            }
            _ => Self::Unavailable(Box::new(problem)),
        }
    }

    /// Why the build in `store` did not open.
    pub(crate) fn from_build(store: &Path, error: &PhpBuildError) -> Self {
        match error {
            PhpBuildError::Lease(error) => Self::from_store(store, error),
            PhpBuildError::BuildChanged(_)
            | PhpBuildError::TargetMismatch { .. }
            | PhpBuildError::UnsupportedHost { .. }
            | PhpBuildError::UnsupportedSapi
            | PhpBuildError::UnsupportedThreadModel
            | PhpBuildError::Runtime(_) => Self::Unavailable(Box::new(php_build_problem(error))),
            _ => Self::Damaged(Box::new(php_build_problem(error))),
        }
    }

    /// Refuses the build at `build`, in `store`, when another Ripht made it.
    pub(crate) fn ensure_made_by_this_ripht(store: &Path, build: &Path) -> Result<(), Self> {
        match MadeBy::read(build).map_err(|error| Self::from_build(store, &error))? {
            MadeBy::Same => Ok(()),
            MadeBy::Older { php_version } => Err(Self::MadeByOlderRipht { php_version }),
            MadeBy::Newer { php_version } => Err(Self::MadeByNewerRipht { php_version }),
        }
    }

    /// Reports a build that `chosen` names, with the way to run another one.
    pub(crate) fn chosen_problem(self, config: &Config, chosen: &PhpSelection<String>) -> Problem {
        match self {
            Self::NotInstalled { store } => {
                let name = name_of(chosen).unwrap_or_default();
                let problem = Problem::not_installed(name, &origin(chosen), &store);
                advise(problem, config, chosen, None)
            }
            Self::MadeByOlderRipht { php_version } => advise(
                Problem::older_build(&php_version),
                config,
                chosen,
                Some(&php_version),
            ),
            Self::MadeByNewerRipht { php_version } => Problem::newer_build(&php_version),
            Self::Damaged(cause) => {
                let problem = match name_of(chosen) {
                    Some(name) => cause.of_damaged_build(name),
                    None => *cause,
                };
                advise(problem, config, chosen, None)
            }
            Self::Unavailable(problem) => *problem,
        }
    }
}

/// Reports that no PHP build can have the name `chosen` gives.
pub(crate) fn invalid_name(config: &Config, chosen: &PhpSelection<String>) -> Problem {
    let problem = Problem::reported(
        CliProblemCode::PhpBuildInvalid,
        format!(
            "'{}'{} is not a valid PHP build name.",
            printable(name_of(chosen).unwrap_or_default()),
            origin(chosen)
        ),
    );
    advise(problem, config, chosen, None)
}

fn name_of(chosen: &PhpSelection<String>) -> Option<&str> {
    match chosen {
        PhpSelection::Environment(name)
        | PhpSelection::Project { build: name, .. }
        | PhpSelection::GlobalDefault(name) => Some(name),
        PhpSelection::ExplicitBuiltin | PhpSelection::FallbackBuiltin => None,
    }
}

/// Where the name in `chosen` comes from, to follow that name in a message.
fn origin(chosen: &PhpSelection<String>) -> String {
    match chosen {
        PhpSelection::Environment(_) => " from RIPHT_PHP_BUILD".to_owned(),
        PhpSelection::Project { file, .. } => format!(" from '{}'", php_path(file).display()),
        PhpSelection::GlobalDefault(_)
        | PhpSelection::ExplicitBuiltin
        | PhpSelection::FallbackBuiltin => String::new(),
    }
}

/// Adds to `problem` how to run another build than the one `chosen` names.
/// `php_version` is that build's PHP, where it is known.
fn advise(
    problem: Problem,
    config: &Config,
    chosen: &PhpSelection<String>,
    php_version: Option<&str>,
) -> Problem {
    let name = name_of(chosen).unwrap_or_default();
    let requested = RequestedPhp::parse(name);
    let released = requested.filter(|requested| requested.is_released());
    let branch = match (php_version, requested) {
        (Some(version), _) => php_branch(version),
        (None, Some(requested)) => requested.branch(),
        (None, None) => php_branch(PHP_VERSION),
    };

    match (chosen, released) {
        (PhpSelection::GlobalDefault(_) | PhpSelection::FallbackBuiltin, _) => {
            problem.next_build(use_by_default(config, &branch))
        }
        (_, Some(_)) => problem.next_build(use_here(config, name)),
        (PhpSelection::Environment(_) | PhpSelection::ExplicitBuiltin, None) => {
            problem.advice("Unset RIPHT_PHP_BUILD or set it to another PHP build.")
        }
        (PhpSelection::Project { .. }, None) => problem.next_build(use_here(config, &branch)),
    }
}

/// `ripht use <php>` for the settings file and build store of `config`.
pub(crate) fn use_here(config: &Config, php: &str) -> Vec<String> {
    let mut command = ["ripht", "use", php].map(str::to_owned).to_vec();
    if let Some(file) = config.config_file()
        && !is_found_here(file)
    {
        command.extend(["--config".to_owned(), php_path(file).display().to_string()]);
    }
    command.extend(store_option(config));
    command
}

/// `ripht use <php> --global` for the build store of `config`.
pub(crate) fn use_by_default(config: &Config, php: &str) -> Vec<String> {
    let mut command = Vec::new();
    if !uses_global_build_store(config)
        && let Some(store) = config.build_store()
    {
        command.extend([
            "env".to_owned(),
            format!("RIPHT_BUILD_STORE={}", php_path(store).display()),
        ]);
    }
    command.extend(["ripht", "use", php, "--global"].map(str::to_owned));
    command
}

/// `ripht remove <name>` for the build store of `config`.
#[cfg_attr(windows, expect(dead_code, reason = "Windows removes no PHP build"))]
pub(crate) fn remove(config: Option<&Config>, name: &str) -> Vec<String> {
    let mut command = ["ripht", "remove", name].map(str::to_owned).to_vec();
    command.extend(config.map(store_option).unwrap_or_default());
    command
}

/// The build store of `config` when `--build-store` named it.
pub(crate) fn store_from_option(config: &Config) -> Option<&Path> {
    let source = config.origin(ConfigKey::BuildStore).winner().source;
    config.build_store().filter(|_| source == ConfigSource::Cli)
}

fn store_option(config: &Config) -> Vec<String> {
    store_from_option(config).map_or_else(Vec::new, |store| {
        vec![
            "--build-store".to_owned(),
            php_path(store).display().to_string(),
        ]
    })
}

/// Whether a command in this directory reads `file` without `--config`.
fn is_found_here(file: &Path) -> bool {
    resolve_php_config(Path::new("."), None, ConfigOverrides::default())
        .is_ok_and(|config| config.config_file() == Some(file))
}
