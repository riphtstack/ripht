use std::convert::Infallible;
use std::ffi::{CString, OsString};
use std::io::{self, IsTerminal};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use clap::Parser;
use ripht::advanced::build::{GenerationLease, RuntimeStore};
use ripht::build::{RuntimeBuildName, RuntimeGenerationId};
use ripht::config::{ConfigError, ConfigOverrides, PhpSelection};

use crate::host_commands::{resolve_config, resolve_php_config, runtime_store_path_if_available};
use crate::{Cli, CommandKind, Problem, run};

const LEASE_ENV: &str = "RIPHT_LEASE_FD";

pub(crate) struct Worker {
    store: PathBuf,
    lease: GenerationLease,
    php: PathBuf,
}

impl Worker {
    pub(crate) fn store(&self) -> &Path {
        &self.store
    }

    pub(crate) fn generation(&self) -> &RuntimeGenerationId {
        self.lease.generation()
    }

    pub(crate) fn php(&self) -> &Path {
        &self.php
    }
}

/// Runs before the engine starts, while the process is still single-threaded.
pub(crate) fn enter(arguments: &[OsString]) -> Result<Option<Worker>, Box<Problem>> {
    let fork_child = std::env::var_os("RIPHT_FORK_CHILD").is_some_and(|value| value == "1");
    let child = fork_child || ripht::is_worker_process();
    let passed = take_descriptor(child);
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|error| {
            Problem::from_os(
                "php_executable_missing",
                "Ripht couldn't find its running executable.",
                &error,
            )
        })?;
    if let Some((store, id)) = worker_generation(&executable) {
        let worker = start_worker(store, id, passed)?;
        #[cfg(feature = "test-support")]
        if !child {
            pause_worker(&worker).map_err(|error| {
                Problem::from_os(
                    "handoff_test_pause_failed",
                    "The PHP hand-off test couldn't resume.",
                    &error,
                )
            })?;
        }
        return Ok(Some(worker));
    }
    drop(passed);
    if child {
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
    let config_file = config_file.as_deref();
    let config = if let Some(app) = &app {
        match resolve_config(app, config_file, overrides) {
            Ok(config) => config,
            Err(_) => return Ok(None),
        }
    } else {
        resolve_php_config(config_file, overrides)
            .map_err(|error| invalid_php_config(error.as_ref()))?
    };
    let selection = select_php(&config)?;
    let lease = match selection {
        PhpSelection::Builtin { explicit: false } if app.is_some() => {
            let Some(lease) = crate::bundled::install(&executable, &config, announce)? else {
                return Ok(None);
            };
            lease
        }
        PhpSelection::Builtin { .. } => return Ok(None),
        PhpSelection::Environment(lease)
        | PhpSelection::Project { build: lease, .. }
        | PhpSelection::GlobalDefault(lease) => lease,
    };

    let descriptor = lease.descriptor_for_exec().map_err(|error| {
        Problem::from_os(
            "php_lease_failed",
            "Ripht couldn't keep the PHP build open.",
            &error,
        )
    })?;
    let error = exec_worker(&lease.worker(), arguments, &descriptor).unwrap_err();
    Err(Problem::from_os(
        "php_exec_failed",
        "Ripht couldn't start the selected PHP build.",
        &error,
    ))
}

pub(crate) fn select_php(
    config: &ripht::config::RiphtConfig,
) -> Result<PhpSelection<GenerationLease>, Box<Problem>> {
    let choice = std::env::var_os("RIPHT_PHP_BUILD");
    if choice.as_deref().is_some_and(|value| value == "builtin") {
        return Ok(PhpSelection::Builtin { explicit: true });
    }
    let store = runtime_store_path_if_available(config)
        .map_err(|error| {
            Problem::from_os(
                "php_home_unavailable",
                "Ripht couldn't open your PHP builds.",
                &error,
            )
        })?
        .map(open_store)
        .transpose()?;
    PhpSelection::resolve(
        config,
        choice.as_deref(),
        |name| {
            let store = store.as_ref().ok_or_else(|| {
                Box::new(Problem::reported(
                    "php_home_unavailable",
                    "Ripht couldn't find your home directory. Set RIPHT_HOME.",
                ))
            })?;
            if let Ok(id) = RuntimeGenerationId::parse(name) {
                return store.lease_worker(&id).map_err(unavailable_build);
            }
            let name = RuntimeBuildName::parse(name).map_err(|error| {
                Problem::with_debug(
                    "php_build_invalid",
                    "Ripht couldn't use the requested PHP build name.",
                    &error,
                )
            })?;
            store.lease_named_worker(&name).map_err(unavailable_build)
        },
        || match &store {
            Some(store) => store.lease_default_worker().map_err(unavailable_build),
            None => Ok(None),
        },
    )
}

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
    let argv0 = arguments.first()?;
    if run::named_php(argv0) || arguments.get(1).is_some_and(|arg| arg == "run") {
        return Some(Startup {
            app: None,
            config_file: None,
            overrides: ConfigOverrides::default(),
            announce: false,
        });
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
        CommandKind::Doctor(args) => {
            let overrides = args.config_overrides();
            (Some(args.app), overrides, !args.json)
        }
        CommandKind::Run(_) => (None, ConfigOverrides::default(), false),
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
    match error.downcast_ref::<ConfigError>() {
        Some(ConfigError::MalformedFile { file, .. }) => Box::new(Problem::reported(
            "config_toml_invalid",
            format!("Ripht couldn't parse TOML in {}.", file.display()),
        )),
        Some(ConfigError::ReadFile { file, .. }) => Box::new(Problem::reported(
            "config_file_unreadable",
            format!("Ripht couldn't read {}.", file.display()),
        )),
        _ => Problem::with_debug(
            "config_invalid",
            "Ripht couldn't use the PHP configuration.",
            error,
        ),
    }
}

fn worker_generation(executable: &Path) -> Option<(&Path, RuntimeGenerationId)> {
    if executable.file_name()? != "worker" {
        return None;
    }
    let generation = executable.parent()?;
    let generations = generation.parent()?;
    if generations.file_name()? != "generations" {
        return None;
    }
    let id = RuntimeGenerationId::parse(generation.file_name()?.to_str()?).ok()?;
    Some((generations.parent()?, id))
}

fn start_worker(
    root: &Path,
    id: RuntimeGenerationId,
    descriptor: Option<OwnedFd>,
) -> Result<Worker, Box<Problem>> {
    let store = open_store(root.to_path_buf())?;
    let inherited = descriptor
        .map(|descriptor| store.adopt_worker_lease(&id, descriptor))
        .transpose()
        .map_err(unavailable_build)?
        .flatten();
    let lease = match inherited {
        Some(lease) => lease,
        None => store.lease_worker(&id).map_err(unavailable_build)?,
    };
    let php = lease.php_entry().map_err(|error| {
        Problem::with_debug(
            "php_link_failed",
            "Ripht couldn't open the PHP command for this build.",
            &error,
        )
    })?;
    Ok(Worker {
        store: store.root().to_owned(),
        lease,
        php,
    })
}

type Store = RuntimeStore<fn(&Path) -> Result<(), Infallible>>;
fn open_store(path: PathBuf) -> Result<Store, Box<Problem>> {
    RuntimeStore::open(
        path,
        (|_: &Path| Ok(())) as fn(&Path) -> Result<(), Infallible>,
    )
    .map_err(unavailable_build)
}

fn unavailable_build(error: impl std::error::Error) -> Box<Problem> {
    Problem::with_debug(
        "php_build_unavailable",
        "Ripht couldn't open the selected PHP build.",
        &error,
    )
}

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

#[cfg(feature = "test-support")]
fn pause_worker(worker: &Worker) -> io::Result<()> {
    use std::time::{Duration, Instant};

    let Some(directory) = std::env::var_os("RIPHT_TEST_HANDOFF_PAUSE").map(PathBuf::from) else {
        return Ok(());
    };
    std::fs::write(directory.join("reached"), worker.generation().as_str())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !directory.join("resume").exists() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
