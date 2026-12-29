//! Selecting and handing off execution to the active PHP build.
//!
//! On macOS and Linux, `php`, `ripht run`, `ripht composer`, `ripht serve`, and
//! `ripht doctor` pick a PHP build using this precedence order:
//! 1. `RIPHT_PHP_BUILD` environment variable (or `"builtin"` to force the PHP
//!    linked into the running binary),
//! 2. the current project's `ripht use` pin in `ripht.toml`,
//! 3. your global default in the build store,
//! 4. the PHP build bundled with this executable (installed on first app use).
//!
//! The `php` that Composer and its scripts start stays on the PHP that runs
//! Composer, whichever build their directory selects.
//!
//! Because PHP is statically linked into each build's worker executable,
//! [`enter`] runs while the process is still single-threaded and `execv`s into
//! the selected build's `worker` binary, passing an open lease file descriptor
//! via `RIPHT_LEASE_FD` so garbage collection cannot remove the build mid-run.
//!
//! On Windows, `php`, `ripht run`, and `ripht composer` run the PHP built into
//! `ripht.exe`, while [`enter`] leases the selected build for `ripht serve` and
//! `ripht doctor`.

use std::convert::Infallible;
#[cfg(unix)]
use std::ffi::CString;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use clap::Parser;
#[cfg(unix)]
use ripht::advanced::build::BuildPublicationStoreError;
use ripht::advanced::build::{BuildLease, BuildStore, BuildStoreError};
use ripht::command::php;
use ripht::config::{ConfigOverrides, PhpSelection};
use ripht_runtime_manifest::{BuildId, BuildName};

use crate::host::resolve_config;
use crate::locations::{
    config_builder, home_problem, missing_home, served_store_path_if_available,
};
use crate::problem::CliProblemCode;
#[cfg(unix)]
use crate::problem::Source;
use crate::unusable_build::{self, UnusableBuild};
use crate::{Cli, CommandKind, Problem, run};

#[cfg(unix)]
const LEASE_ENV: &str = "RIPHT_LEASE_FD";

/// Active lease for the selected PHP build used by `ripht serve`,
/// `ripht doctor`, and Unix handed-off `ripht run` / `php` invocations.
pub(crate) struct LeasedBuild {
    store: PathBuf,
    lease: BuildLease,
    #[cfg(unix)]
    php: PathBuf,
}

impl LeasedBuild {
    pub(crate) fn store(&self) -> &Path {
        &self.store
    }

    pub(crate) fn build_id(&self) -> &BuildId {
        self.lease.build_id()
    }

    /// Path reported as `PHP_BINARY` to PHP scripts.
    ///
    /// On macOS and Linux this is the build's `php` entry point. On Windows,
    /// returns `None` because a stored build's worker binary speaks Ripht's
    /// CLI rather than `php`'s flags.
    pub(crate) fn php_binary(&self) -> Option<&Path> {
        #[cfg(unix)]
        {
            Some(&self.php)
        }
        #[cfg(windows)]
        {
            None
        }
    }
}

/// Resolves the PHP build for `arguments` and either hands off to it or
/// returns its active [`LeasedBuild`] lease.
///
/// On macOS and Linux, runs before PHP or any worker threads start: if the
/// process is already running from a build store's `worker` binary, adopts its
/// lease and returns `Ok(Some(worker))`; otherwise selects the build and
/// replaces the process via `execv`. On Windows, returns a lease for
/// `ripht serve` and `ripht doctor`, and `Ok(None)` for `ripht run`.
pub(crate) fn enter(arguments: &[OsString]) -> Result<Option<LeasedBuild>, Box<Problem>> {
    #[cfg(unix)]
    let php_child = crate::problem::is_env_enabled("RIPHT_CHILD_PROCESS");
    #[cfg(unix)]
    let child = php_child || ripht::advanced::serve::worker::is_worker_process();
    #[cfg(unix)]
    let passed = take_descriptor(child);
    let executable = running_executable()?;
    #[cfg(unix)]
    if let Some((store, id)) = stored_build_from_executable(&executable) {
        let build = adopt_leased_build(store, id, passed)?;
        #[cfg(feature = "test-support")]
        if !child {
            pause_handoff(&build).expect("the hand-off test lets the worker go on");
        }
        return Ok(Some(build));
    }
    #[cfg(unix)]
    drop(passed);
    #[cfg(unix)]
    if child {
        return Ok(None);
    }
    #[cfg(all(unix, feature = "composer"))]
    if arguments
        .first()
        .is_some_and(|argv0| ripht::composer::is_php_of_composer(argv0))
    {
        return Ok(None);
    }

    let Some(Startup {
        app,
        config_file,
        overrides,
        announce,
    }) = application(arguments)
    else {
        return Ok(None);
    };
    #[cfg(windows)]
    if app.is_none() {
        return Ok(None);
    }
    let config_file = config_file.as_deref();
    let config = if let Some(app) = &app {
        match resolve_config(app, config_file, overrides) {
            Ok(config) => config,
            Err(_) => return Ok(None),
        }
    } else {
        // php runs from a deleted directory too. No project chooses its build there.
        let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        config_builder(Path::new("."), directory, config_file)
            .cli(overrides)
            .build_php_selection()
            .map_err(|error| invalid_php_config(&error))?
    };
    let lease = match select_php(&config)? {
        PhpSelection::FallbackBuiltin if app.is_some() => {
            let Some(lease) = crate::bundled::install(&executable, &config, announce)? else {
                return Ok(None);
            };
            lease
        }
        PhpSelection::ExplicitBuiltin | PhpSelection::FallbackBuiltin => return Ok(None),
        PhpSelection::Environment(lease)
        | PhpSelection::Project { build: lease, .. }
        | PhpSelection::GlobalDefault(lease) => lease,
    };

    #[cfg(unix)]
    {
        let descriptor = lease.descriptor_for_exec().map_err(|error| {
            Box::new(Problem::io(
                CliProblemCode::PhpLeaseFailed,
                "Ripht could not keep the PHP build open.",
                &error,
            ))
        })?;
        let error = exec_worker(&lease.worker(), arguments, &descriptor).unwrap_err();
        let problem = Problem::io(
            CliProblemCode::PhpExecFailed,
            "Ripht could not start the selected PHP build.",
            &error,
        );
        Err(Box::new(match error.raw_os_error() {
            Some(libc::ENOEXEC | libc::ENOENT) => {
                refusal(UnusableBuild::Damaged(Box::new(problem)), &config)
            }
            _ => problem,
        }))
    }
    #[cfg(windows)]
    {
        let store = crate::locations::served_store_path(&config)
            .map_err(|error| Box::new(home_problem(&error)))?;
        Ok(Some(LeasedBuild { store, lease }))
    }
}

/// Returns the canonical path of the current executable, stripping any Windows
/// `\\?\` verbatim prefix.
pub(crate) fn running_executable() -> Result<PathBuf, Box<Problem>> {
    std::env::current_exe()
        .and_then(dunce::canonicalize)
        .map_err(|error| {
            Box::new(Problem::io(
                CliProblemCode::PhpExecutableMissing,
                "Ripht could not find its running executable.",
                &error,
            ))
        })
}

/// Leases the PHP build `config` and `RIPHT_PHP_BUILD` select, and refuses one
/// that cannot run, with the way to run another.
pub(crate) fn select_php(config: &ripht::Config) -> Result<PhpSelection<BuildLease>, Box<Problem>> {
    let (chosen, store) = chosen_php(config)?;
    let lease = match (&chosen, store) {
        (PhpSelection::ExplicitBuiltin, _) => return Ok(PhpSelection::ExplicitBuiltin),
        (PhpSelection::FallbackBuiltin, _) => return Ok(PhpSelection::FallbackBuiltin),
        (_, None) => return Err(Box::new(home_problem(&missing_home()))),
        (PhpSelection::GlobalDefault(_), Some(store)) => lease(&store, |store| {
            store
                .lease_default_worker()?
                .ok_or(BuildStoreError::NoCurrentBuild)
        }),
        (
            PhpSelection::Environment(name) | PhpSelection::Project { build: name, .. },
            Some(store),
        ) => match (BuildId::parse(name), BuildName::parse(name)) {
            (Ok(id), _) => lease(&store, |store| store.lease_build_worker(&id)),
            (_, Ok(name)) => lease(&store, |store| store.lease_named_worker(&name)),
            (_, Err(_)) => return Err(Box::new(unusable_build::invalid_name(config, &chosen))),
        },
    }
    .map_err(|unusable| Box::new(unusable.chosen_problem(config, &chosen)))?;

    Ok(match chosen {
        PhpSelection::Environment(_) => PhpSelection::Environment(lease),
        PhpSelection::Project { file, .. } => PhpSelection::Project { file, build: lease },
        _ => PhpSelection::GlobalDefault(lease),
    })
}

/// The name of the PHP build that `config` and `RIPHT_PHP_BUILD` select, and
/// the store that holds it.
fn chosen_php(
    config: &ripht::Config,
) -> Result<(PhpSelection<String>, Option<Store>), Box<Problem>> {
    let choice = std::env::var_os("RIPHT_PHP_BUILD");
    if choice.as_deref().is_some_and(|value| value == "builtin") {
        return Ok((PhpSelection::ExplicitBuiltin, None));
    }
    let store = served_store_path_if_available(config)
        .map_err(|error| Box::new(home_problem(&error)))?
        .map(open_store)
        .transpose()?;
    let chosen = PhpSelection::resolve(
        config,
        choice.as_deref(),
        |name| Ok::<_, Box<Problem>>(name.to_owned()),
        || {
            let default = store.as_ref().map(BuildStore::default_build).transpose();
            Ok(default
                .map_err(unavailable_build)?
                .flatten()
                .map(|default| default.name.to_string()))
        },
    )?;
    Ok((chosen, store))
}

/// Reports that the PHP build `config` and `RIPHT_PHP_BUILD` select is
/// `unusable`, with the way to run another.
pub(crate) fn refusal(unusable: UnusableBuild, config: &ripht::Config) -> Problem {
    match chosen_php(config) {
        Ok((chosen, _)) => unusable.chosen_problem(config, &chosen),
        Err(problem) => *problem,
    }
}

fn lease(
    store: &Store,
    lease: impl FnOnce(&Store) -> Result<BuildLease, BuildStoreError<Infallible>>,
) -> Result<BuildLease, UnusableBuild> {
    let lease = lease(store).map_err(|error| UnusableBuild::from_store(store.root(), &error))?;
    UnusableBuild::ensure_made_by_this_ripht(store.root(), lease.path())?;
    Ok(lease)
}

#[cfg(unix)]
fn exec_worker(
    worker: &Path,
    arguments: &[OsString],
    descriptor: &OwnedFd,
) -> io::Result<Infallible> {
    let program = CString::new(worker.as_os_str().as_bytes())?;
    let arguments = arguments
        .iter()
        .map(|argument| CString::new(argument.as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let argv: Vec<_> = arguments
        .iter()
        .map(|argument| argument.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();

    // SAFETY: the process is still single-threaded. The path and argv are
    // NUL-terminated, and the descriptor remains open through exec.
    unsafe {
        std::env::set_var(LEASE_ENV, descriptor.as_raw_fd().to_string());
        libc::execv(program.as_ptr(), argv.as_ptr());
        let error = io::Error::last_os_error();
        std::env::remove_var(LEASE_ENV);
        Err(error)
    }
}

struct Startup {
    app: Option<PathBuf>,
    config_file: Option<PathBuf>,
    overrides: ConfigOverrides,
    announce: bool,
}

fn application(arguments: &[OsString]) -> Option<Startup> {
    let (argv0, rest) = arguments.split_first()?;
    let php = |config_file: Option<&OsStr>| Startup {
        app: None,
        config_file: config_file.map(PathBuf::from),
        overrides: ConfigOverrides::default(),
        announce: false,
    };
    if php::is_php_name(argv0) {
        return Some(php(None));
    }
    if let Some((command, rest)) = rest.split_first()
        && command == "run"
    {
        return Some(php(run::split_config(rest).and_then(|(file, _)| file)));
    }
    #[cfg(feature = "composer")]
    if let Some((cli, _)) = crate::split_passed_on(arguments)
        && matches!(cli.command, CommandKind::Composer)
    {
        return Some(php(cli.config.as_deref().map(Path::as_os_str)));
    }
    let cli = Cli::try_parse_from(arguments).ok()?;
    let (app, overrides, announce) = match cli.command {
        CommandKind::Serve(args) => {
            let overrides = args.config_overrides();
            let announce = match args.log_format {
                crate::LogFormat::Compact => true,
                crate::LogFormat::Auto => io::stderr().is_terminal(),
                crate::LogFormat::Json => false,
            };
            (Some(args.app), overrides, announce)
        }
        CommandKind::Doctor(args) if !args.cargo => {
            let overrides = args.config_overrides();
            (Some(args.app), overrides, !args.json)
        }
        CommandKind::Run(_) => return Some(php(cli.config.as_deref().map(Path::as_os_str))),
        _ => return None,
    };
    Some(Startup {
        app,
        config_file: cli.config,
        overrides,
        announce,
    })
}

fn invalid_php_config(error: &(dyn std::error::Error + 'static)) -> Box<Problem> {
    Box::new(crate::locations::settings_problem(error))
}

#[cfg(unix)]
fn stored_build_from_executable(executable: &Path) -> Option<(&Path, BuildId)> {
    if executable.file_name()? != "worker" {
        return None;
    }
    let generation = executable.parent()?;
    let generations = generation.parent()?;
    if generations.file_name()? != "generations" {
        return None;
    }
    let id = BuildId::parse(generation.file_name()?.to_str()?).ok()?;
    Some((generations.parent()?, id))
}

#[cfg(unix)]
fn adopt_leased_build(
    root: &Path,
    id: BuildId,
    descriptor: Option<OwnedFd>,
) -> Result<LeasedBuild, Box<Problem>> {
    let store = open_store(root.to_path_buf())?;
    let inherited = descriptor
        .map(|descriptor| store.adopt_worker_lease(&id, descriptor))
        .transpose()
        .map_err(unavailable_build)?
        .flatten();
    let lease = match inherited {
        Some(lease) => lease,
        None => store.lease_build_worker(&id).map_err(unavailable_build)?,
    };
    let php = php_entry(&lease)?;
    Ok(LeasedBuild {
        store: store.root().to_owned(),
        lease,
        php,
    })
}

/// The `php` that starts the worker of `lease`'s build, made on first use.
#[cfg(unix)]
pub(crate) fn php_entry(lease: &BuildLease) -> Result<PathBuf, Box<Problem>> {
    lease.php_entry().map_err(|error| {
        let (path, source, reason) = match error {
            BuildPublicationStoreError::Io { path, source, .. } => {
                (path, Source::Os, source.to_string())
            }
            BuildPublicationStoreError::UnsafePath { path, reason } => {
                (path, Source::Ripht, reason)
            }
            error => (lease.path().to_owned(), Source::Ripht, error.to_string()),
        };
        let message = format!(
            "Ripht could not set up the php command for this build at '{}'.",
            path.display()
        );
        Box::new(Problem::reported(CliProblemCode::PhpLinkFailed, message).external(source, reason))
    })
}

type Store = BuildStore<fn(&Path) -> Result<(), Infallible>>;
fn open_store(path: PathBuf) -> Result<Store, Box<Problem>> {
    BuildStore::open(
        path,
        (|_: &Path| Ok(())) as fn(&Path) -> Result<(), Infallible>,
    )
    .map_err(unavailable_build)
}

fn unavailable_build(error: BuildStoreError<Infallible>) -> Box<Problem> {
    Box::new(Problem::store(&error))
}

#[cfg(unix)]
fn take_descriptor(child: bool) -> Option<OwnedFd> {
    let value = std::env::var_os(LEASE_ENV)?;
    // SAFETY: the process has not started PHP or any threads.
    unsafe { std::env::remove_var(LEASE_ENV) };
    if child {
        return None;
    }
    let descriptor: libc::c_int = value.to_str()?.parse().ok()?;
    if descriptor < 3 {
        return None;
    }
    // SAFETY: F_GETFD validates the number without taking ownership.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0 {
        return None;
    }
    // SAFETY: the descriptor was open at startup, before other code could claim it.
    let fd = unsafe { OwnedFd::from_raw_fd(descriptor) };
    // SAFETY: fd owns this descriptor while F_SETFD updates its flags.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return None;
    }
    Some(fd)
}

#[cfg(all(unix, feature = "test-support"))]
fn pause_handoff(build: &LeasedBuild) -> io::Result<()> {
    use std::time::{Duration, Instant};

    let Some(directory) = std::env::var_os("RIPHT_TEST_HANDOFF_PAUSE").map(PathBuf::from) else {
        return Ok(());
    };
    std::fs::write(directory.join("reached"), build.build_id().as_str())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !directory.join("resume").exists() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
