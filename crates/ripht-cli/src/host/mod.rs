//! Application host commands: `ripht serve`, `ripht ext`, and `ripht doctor`.
//!
//! - [`serve`] runs a Composer PHP application behind a managed worker pool.
//! - [`ext`] lists compiled extensions and runs `composer check-platform-reqs`.
//! - [`doctor`] verifies PHP build agreement, Composer requirements, and a
//!   live probe request (or checks only the Cargo prefix with `--cargo`).

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use ripht::advanced::build::BuildStoreError;
use ripht::advanced::execution::php_path;
use ripht::advanced::runtime::RuntimeError;
use ripht::advanced::serve::{
    HostServeError, PhpBuildServer, PoolConfig, ResolverBuildError, ResolverConfig, WorkerCount,
    WorkerProtocolError,
};
use ripht::config::{ConfigKey, ConfigOverrides};
use ripht::execution::PHP_VERSION;
use ripht::extension::RegisteredExtensions;
use ripht::runtime::RuntimeProfile;
use ripht::{Config, PhpBuild, PhpBuildError, ServeError, ServeErrorKind};
use ripht_runtime_manifest::{BuildId, LicenseNoticesError};

use crate::composer;
use crate::handoff::{LeasedBuild, refusal};
use crate::locations::{config_builder, home_problem, served_store_path};
use crate::made_by::php_branch;
use crate::problem::{CliProblemCode, Problem, ProblemCode, Source, shell_text};
use crate::run::{INSTALL, MissingAutoload, child_autoload};
use crate::unusable_build::{UnusableBuild, use_by_default};
use crate::{DoctorArgs, ServeArgs};

pub(crate) mod doctor;
mod doctor_builds;
pub(crate) mod ext;
mod redirected_stdout;
mod request_log;
pub(crate) mod serve;
mod stderr_log;

/// Startup timeout for each worker process (the first launch after installing
/// a build can be slow on macOS while the OS verifies the binary).
pub(super) const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

impl ServeArgs {
    pub(crate) fn config_overrides(&self) -> ConfigOverrides {
        let mut overrides = ConfigOverrides::default();
        overrides.public_root = self.public.clone();
        overrides.front_controller = self.front_controller.clone();
        overrides.build_store = self.build_store.clone();
        overrides.address = self.address.clone();
        overrides.workers = self.workers;
        overrides.limits.request_timeout = self.request_timeout;
        overrides.limits.connection_idle_timeout = self.connection_idle_timeout;
        overrides.limits.write_timeout = self.write_timeout;
        overrides.limits.max_connections = self.max_connections;
        overrides.limits.request_body_limit = self.request_body_limit;
        overrides.limits.request_body_budget = self.request_body_budget;
        overrides.limits.request_body_timeout = self.request_body_timeout;
        overrides.limits.response_buffer_limit = self.response_buffer_limit;
        overrides.limits.response_buffer_budget = self.response_buffer_budget;
        overrides.trusted_proxy_networks =
            (!self.trusted_proxy.is_empty()).then(|| self.trusted_proxy.clone());
        overrides.trusted_proxy_headers =
            (!self.trusted_proxy_header.is_empty()).then(|| self.trusted_proxy_header.clone());
        overrides.trace_include = (!self.trace.is_empty()).then(|| self.trace.clone());
        overrides.trace_exclude =
            (!self.trace_exclude.is_empty()).then(|| self.trace_exclude.clone());
        overrides.php_ini = self.define.clone();
        overrides
    }
}

impl DoctorArgs {
    pub(crate) fn config_overrides(&self) -> ConfigOverrides {
        let mut overrides = ConfigOverrides::default();
        overrides.public_root = self.public.clone();
        overrides.front_controller = self.front_controller.clone();
        overrides.build_store = self.build_store.clone();
        overrides
    }
}

pub(crate) fn resolve_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<Config, Box<dyn Error>> {
    Ok(
        config_builder(app_root, std::env::current_dir()?, config_file)
            .cli(overrides)
            .build()?,
    )
}

/// The names of the variables that start like a setting and set none.
pub(super) fn unknown_variables(config: &Config) -> Vec<Cow<'_, str>> {
    config
        .unknown_variables()
        .iter()
        .map(|name| name.to_string_lossy())
        .collect()
}

pub(super) fn unknown_variable_warning(name: &str) -> String {
    format!("Unknown Ripht environment variable {name}. Check for a typo.")
}

pub(super) fn application_problem(path: &Path, error: &io::Error) -> Problem {
    Problem::io(
        CliProblemCode::ApplicationUnavailable,
        format!("Ripht could not open '{}'.", path.display()),
        error,
    )
}

pub(crate) fn php_build_problem(error: &PhpBuildError) -> Problem {
    Problem::from_library(error).expect("registered PHP build error")
}

fn missing_build(config: &Config) -> Problem {
    Problem::reported(
        CliProblemCode::BuildLoadFailed,
        "No PHP build is ready to use.",
    )
    .next_build(use_by_default(config, &php_branch(PHP_VERSION)))
}

pub(super) fn load_configured_build(
    config: &Config,
    announce: bool,
) -> Result<PhpBuild, Box<Problem>> {
    use ripht::config::PhpSelection;
    let selection = crate::handoff::select_php(config)?;
    let store = served_store_path(config).map_err(|error| Box::new(home_problem(&error)))?;
    let lease = match selection {
        PhpSelection::FallbackBuiltin => {
            let executable = std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .map_err(|error| {
                    Box::new(Problem::io(
                        CliProblemCode::PhpExecutableMissing,
                        "Ripht could not find its executable.",
                        &error,
                    ))
                })?;
            crate::bundled::install(&executable, config, announce)?
        }
        PhpSelection::ExplicitBuiltin => None,
        PhpSelection::Environment(lease)
        | PhpSelection::Project { build: lease, .. }
        | PhpSelection::GlobalDefault(lease) => Some(lease),
    };
    match lease {
        Some(lease) => load_build(&store, lease.build_id(), config),
        None => load_current_build(&store, config),
    }
}

/// Opens the build `id` in `store`, which `config` and `RIPHT_PHP_BUILD` select.
pub(super) fn load_build(
    store: &Path,
    id: &BuildId,
    config: &Config,
) -> Result<PhpBuild, Box<Problem>> {
    PhpBuild::by_id(store, id)
        .map_err(|error| Box::new(refusal(UnusableBuild::from_build(store, &error), config)))
}

pub(super) fn load_current_build(store: &Path, config: &Config) -> Result<PhpBuild, Box<Problem>> {
    PhpBuild::current(store).map_err(|error| {
        let problem = match &error {
            PhpBuildError::Io { path, source }
                if path == store && source.kind() == io::ErrorKind::NotFound =>
            {
                missing_build(config)
            }
            PhpBuildError::Lease(
                BuildStoreError::NoCurrentBuild
                | BuildStoreError::CurrentUnusable { .. }
                | BuildStoreError::BuildMissing { .. },
            ) => missing_build(config),
            _ => php_build_problem(&error),
        };
        Box::new(problem.debug(&error))
    })
}

pub(super) fn application_resolver_config(
    document_root: &Path,
    front_controller: &Path,
) -> Result<ResolverConfig, Box<Problem>> {
    ensure_relative_cli_path(document_root, "--public")?;
    let entry_script = front_controller
        .strip_prefix(document_root)
        .unwrap_or(front_controller);
    ensure_relative_cli_path(entry_script, "--front-controller")?;

    let mut config = ResolverConfig::default();
    config.public_root = document_root.to_path_buf();
    config.front_controller = front_controller.to_path_buf();
    config.index = vec![slash_path(entry_script), "index.html".to_string()];

    Ok(config)
}

pub(super) fn ensure_relative_cli_path(path: &Path, flag: &str) -> Result<(), Box<Problem>> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(Box::new(Problem::reported(
            CliProblemCode::ApplicationPathInvalid,
            format!("{flag} needs a path inside the application directory."),
        )));
    }

    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::Prefix(_)
        )
    }) {
        return Err(Box::new(Problem::reported(
            CliProblemCode::ApplicationPathInvalid,
            format!("{flag} needs a path inside the application directory."),
        )));
    }

    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The server that `ripht serve` runs and that `ripht doctor` tests. Its workers
/// must announce `extensions`, so a worker built from other code is refused.
pub(super) fn application_server(
    app: &Path,
    bundle: &PhpBuild,
    config: &Config,
    resolver: ResolverConfig,
    pool: PoolConfig,
    extensions: &RegisteredExtensions,
) -> PhpBuildServer {
    PhpBuildServer::directory(app, bundle.clone())
        .php_ini(config)
        .pool(pool)
        .http_settings(config)
        .extensions(extensions)
        .resolver(resolver)
}

/// Checks that the PHP children of `app` have a Composer autoload file to load.
pub(super) fn ensure_child_autoload(app: &Path, entry: &str) -> Result<(), Box<Problem>> {
    let Err(missing) = child_autoload(app) else {
        return Ok(());
    };
    let problem = Problem::reported(CliProblemCode::ChildAutoloadMissing, missing.message(entry));
    Err(Box::new(match missing {
        MissingAutoload::ComposerJson => problem,
        MissingAutoload::File => problem.next(INSTALL.iter().copied()),
    }))
}

/// Checks that the `[php.ini]` entries fit in what a worker hands a PHP child:
/// 2,048 bytes.
pub(super) fn ensure_child_ini_fits(
    server: &PhpBuildServer,
    build: Option<&LeasedBuild>,
    config: &Config,
    bundle: &PhpBuild,
) -> Result<(), Box<Problem>> {
    match server.fits_child_ini(build.and_then(LeasedBuild::php_binary)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(Problem::reported(
            CliProblemCode::ServePhpIniTooLong,
            "The [php.ini] entries are too long for PHP children: they must fit in 2,048 bytes with Ripht's own settings.",
        ))),
        Err(error) => Err(Box::new(serve_problem(&error, config, bundle))),
    }
}

pub(super) fn host_pool_config(workers: NonZeroU32) -> Result<PoolConfig, Box<dyn Error>> {
    let builder = PoolConfig::builder(WorkerCount::Fixed(workers))
        .startup_timeout(WORKER_STARTUP_TIMEOUT)
        .shutdown_grace(Duration::from_secs(5));
    // The CLI test worker responds only to an executed worker's handshake.
    #[cfg(feature = "test-support")]
    let builder = if std::env::var_os("RIPHT_TEST_EXEC_WORKERS").is_some() {
        builder.process_model(ripht::ProcessModel::Exec)
    } else {
        builder
    };
    Ok(builder.build()?)
}

/// What `error` says about a PHP worker that did not start, its cause included.
fn worker_problem(error: &RuntimeError) -> Option<String> {
    match error {
        RuntimeError::WorkerStartupFailed(_) => Some(format!("{error}.")),
        RuntimeError::WorkerNotStarted {
            program,
            missing_dir,
            source,
        } => {
            let place = missing_dir
                .as_ref()
                .map(|directory| format!(" in {}", php_path(directory).display()))
                .unwrap_or_default();

            Some(format!(
                "Ripht could not start PHP worker {}{place}: {source}.",
                php_path(program).display()
            ))
        }
        _ => None,
    }
}

/// Names the setting behind an application path that cannot be served, where it
/// comes from, and the path.
pub(super) fn resolver_problem(error: &ResolverBuildError, config: &Config) -> Problem {
    use ResolverBuildError as Refused;

    let public = (ConfigKey::PublicRoot, config.public_root());
    let front_controller = (ConfigKey::FrontController, config.front_controller());
    let ((key, path), what) = match error {
        Refused::PublicRootInvalid { .. }
        | Refused::PublicRootUnresolvable { .. }
        | Refused::PublicRootOpen { .. } => (public, "is not a directory Ripht can open"),
        Refused::FrontControllerInvalid { .. } | Refused::FrontControllerNotAFile { .. } => {
            (front_controller, "is not a file Ripht can open")
        }
        Refused::FrontControllerOutsidePublicRoot { .. }
        | Refused::FrontControllerEscapesPublicRoot { .. } => {
            (front_controller, "leads outside the public directory")
        }
        Refused::FrontControllerNotPhp { .. } => (front_controller, "is not a PHP file"),
        _ => {
            return Problem::reported(
                CliProblemCode::ServeResolverInvalid,
                "Ripht could not open the application.",
            )
            .debug(error);
        }
    };
    let path = config.app_root().join(path);
    let exists = path.exists();
    let problem = Problem::reported(
        CliProblemCode::ServeResolverInvalid,
        format!(
            "{key} from {} is '{}', which {}.",
            config.origin(key).winner().described(),
            php_path(&path).display(),
            if exists { what } else { "does not exist" }
        ),
    );
    if exists {
        problem.debug(error)
    } else {
        problem
    }
}

pub(super) fn serve_problem(error: &ServeError, config: &Config, bundle: &PhpBuild) -> Problem {
    if error.kind() == ServeErrorKind::PhpVersionMismatch {
        return Problem::reported(
            CliProblemCode::PhpVersionMismatch,
            format!(
                "The selected build uses PHP {}. This Ripht executable uses PHP {}.",
                bundle.metadata().php_version(),
                PHP_VERSION
            ),
        )
        .next_build(use_by_default(config, &php_branch(PHP_VERSION)))
        .debug(error);
    }
    let cause = error.get_ref();
    let worker = cause.and_then(worker_failure);
    if let Some(message) = worker.and_then(worker_problem) {
        return Problem::reported(CliProblemCode::ServeWorkerFailed, message);
    }
    if let Some(refused) = cause.and_then(|cause| cause.downcast_ref::<ResolverBuildError>()) {
        return resolver_problem(refused, config);
    }
    if let Some(source) = cause.and_then(system_error) {
        let address = config.address();
        let message = match source.kind() {
            io::ErrorKind::AddrInUse => {
                format!("The address {address} is already in use. Choose another with --address.")
            }
            io::ErrorKind::AddrNotAvailable => format!(
                "The address {address} does not belong to this computer. Choose another with --address."
            ),
            _ => "Ripht could not start or keep the web server running.".to_owned(),
        };
        return Problem::io(CliProblemCode::ServeStartFailed, message, source).debug(error);
    }
    if matches!(worker, Some(RuntimeError::StartupTimeout)) {
        return Problem::reported(
            CliProblemCode::ServeWorkerStartupTimeout,
            format!(
                "A PHP worker was not ready within {} seconds. Start the server again: the first start after installing a PHP build can be slow.",
                WORKER_STARTUP_TIMEOUT.as_secs()
            ),
        )
        .debug(error);
    }
    if error.kind() == ServeErrorKind::WorkerNotReady {
        // A worker that another Ripht made does not understand this one.
        return match UnusableBuild::ensure_made_by_this_ripht(bundle.root(), bundle.root()) {
            Err(unusable) => refusal(unusable, config),
            Ok(()) => Problem::reported(
                CliProblemCode::ServeWorkerNotReady,
                "A PHP worker exited before it was ready.",
            )
            .debug(error),
        };
    }
    let (code, message) = match error.kind() {
        ServeErrorKind::Application => (
            CliProblemCode::ServeApplicationInvalid,
            "Ripht could not open the PHP application. Check its public directory and front controller.",
        ),
        ServeErrorKind::RuntimeIdentityMismatch => (
            CliProblemCode::ServeBuildMismatch,
            "The application expects a different PHP build.",
        ),
        ServeErrorKind::PhpBuild | ServeErrorKind::PhpBuildPathNotUtf8 => (
            CliProblemCode::ServeWorkerUnavailable,
            "Ripht could not open the executable for the selected PHP build.",
        ),
        ServeErrorKind::Extensions => (
            CliProblemCode::ServeExtensionsInvalid,
            "Two application routes use the same address.",
        ),
        _ => (
            CliProblemCode::ServeStartFailed,
            "Ripht could not start or keep the web server running.",
        ),
    };
    Problem::reported(code, message).debug(error)
}

/// The host's failure; when cleaning up failed too, the one before it.
fn host_failure<'a>(cause: &'a (dyn Error + Send + Sync + 'static)) -> Option<&'a HostServeError> {
    let mut failure = cause.downcast_ref::<HostServeError>()?;
    while let HostServeError::Cleanup { operation, .. } = failure {
        failure = operation;
    }

    Some(failure)
}

/// The worker's failure; when cleaning up failed too, the one before it.
fn worker_failure<'a>(cause: &'a (dyn Error + Send + Sync + 'static)) -> Option<&'a RuntimeError> {
    let mut failure = match (host_failure(cause), cause.downcast_ref::<PhpBuildError>()) {
        (Some(HostServeError::Runtime(error)), _) | (_, Some(PhpBuildError::Runtime(error))) => {
            error
        }
        _ => cause.downcast_ref::<RuntimeError>()?,
    };
    while let RuntimeError::Cleanup { operation, .. } = failure {
        failure = operation;
    }

    Some(failure)
}

/// The operating system's error, if one caused the failure.
fn system_error<'a>(cause: &'a (dyn Error + Send + Sync + 'static)) -> Option<&'a io::Error> {
    if let Some(HostServeError::Bind { source, .. } | HostServeError::ProvidedListener(source)) =
        host_failure(cause)
    {
        return Some(source);
    }
    if let Some(
        RuntimeError::Io(source)
        | RuntimeError::WorkerApplicationStdout(source)
        | RuntimeError::Protocol(WorkerProtocolError::Io(source)),
    ) = worker_failure(cause)
    {
        return Some(source);
    }
    match cause.downcast_ref::<PhpBuildError>() {
        Some(PhpBuildError::Io { source, .. }) => Some(source),
        Some(PhpBuildError::LicenseNotices(
            LicenseNoticesError::ReadDirectory { source, .. }
            | LicenseNoticesError::ReadNotice { source, .. },
        )) => Some(source),
        Some(PhpBuildError::LicenseNotices(LicenseNoticesError::UnsafeRoot { source, .. })) => {
            source.as_ref()
        }
        _ => cause.downcast_ref::<io::Error>(),
    }
}

pub(super) fn elapsed_millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn profile_message(profile: &RuntimeProfile) -> String {
    [
        format!(
            "PHP {} ({:?}, {:?})",
            profile.php_version(),
            profile.sapi(),
            profile.thread_model()
        ),
        format!("target: {}", profile.target().as_str()),
        format!("provider: {}", profile.provenance().provider()),
        format!("fingerprint: {}", profile.runtime_fingerprint()),
        format!(
            "extensions: {}",
            profile
                .extensions()
                .iter()
                .map(|entry| entry.name().as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ]
    .join("\n")
}

pub(super) fn composer_problem(
    report: &composer::ComposerReport,
    app: &Path,
    include_output: bool,
) -> Problem {
    use composer::ComposerFailureCode::{
        ExitNonzero, InvalidJson, LockMissing, NotFound, PathInvalid, SpawnFailed, Timeout,
        Unavailable,
    };
    let code = report.failure_code.unwrap_or(SpawnFailed);
    let message = match code {
        LockMissing => {
            "Generate composer.lock in the application directory before checking its PHP requirements."
        }
        NotFound | Unavailable => report.error.as_deref().unwrap_or_default(),
        PathInvalid => "Check the Composer executable or PHAR supplied with --composer.",
        SpawnFailed => "Ripht could not start Composer.",
        ExitNonzero => "This PHP build did not pass the Composer requirements check.",
        Timeout => "Composer took too long to check the PHP requirements.",
        InvalidJson => "Composer returned an unreadable requirements report.",
    };
    let mut problem = Problem::reported(ProblemCode::Library(code.as_str()), message.to_owned());
    let unmet = report.unmet_requirements();
    if code == ExitNonzero && !unmet.is_empty() {
        problem = problem.advice(format!("In composer.lock, {}.", unmet.join("; ")));
    } else if code == ExitNonzero {
        if include_output && let Some(text) = &report.error {
            problem = problem.external(Source::Composer, text);
        } else {
            let check =
                ["ripht", "ext", "check", &php_path(app).to_string_lossy()].map(str::to_owned);
            problem = problem.advice(format!(
                "Run `{}` to see what Composer reports.",
                shell_text(&check)
            ));
        }
    } else if include_output
        && let Some(error) = &report.error
        && error != message
    {
        problem = problem.debug(error);
    }
    problem
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused() -> io::Error {
        io::ErrorKind::PermissionDenied.into()
    }

    #[test]
    fn a_worker_failure_is_found_behind_a_failed_cleanup() {
        let cleanup = |operation| RuntimeError::Cleanup {
            operation: Box::new(operation),
            cleanup: Box::new(RuntimeError::UnexpectedEof),
        };
        let causes: [Box<dyn Error + Send + Sync>; 5] = [
            RuntimeError::StartupTimeout.into(),
            PhpBuildError::Runtime(RuntimeError::StartupTimeout).into(),
            HostServeError::Runtime(RuntimeError::StartupTimeout).into(),
            HostServeError::Runtime(cleanup(RuntimeError::StartupTimeout)).into(),
            HostServeError::Cleanup {
                operation: Box::new(HostServeError::Runtime(RuntimeError::StartupTimeout)),
                cleanup: RuntimeError::UnexpectedEof,
            }
            .into(),
        ];

        for cause in causes {
            assert!(
                matches!(
                    worker_failure(cause.as_ref()),
                    Some(RuntimeError::StartupTimeout)
                ),
                "{cause}"
            );
        }
        assert!(worker_failure(&HostServeError::ListenerStopped).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_problem_names_a_path_as_windows_shows_it() {
        use ripht::advanced::build::BuildPublicationStoreError;

        let temp = tempfile::tempdir().unwrap();
        let config = Config::load(temp.path()).unwrap();
        let path = || Path::new(r"\\?\C:\builds\worker.exe").to_path_buf();

        for message in [
            worker_problem(&RuntimeError::WorkerNotStarted {
                program: path(),
                missing_dir: Some(Path::new(r"\\?\C:\app").to_path_buf()),
                source: refused(),
            })
            .unwrap(),
            resolver_problem(
                &ResolverBuildError::FrontControllerNotAFile {
                    front_controller: "public/index.php".into(),
                },
                &config,
            )
            .to_string(),
            Problem::not_installed("cedar", "", &path()).to_string(),
            php_build_problem(&PhpBuildError::Io {
                path: path(),
                source: refused(),
            })
            .to_string(),
            crate::bundled::verify(&path(), &path())
                .unwrap_err()
                .to_string(),
            Problem::store(&BuildStoreError::<PhpBuildError>::Storage(
                BuildPublicationStoreError::TransactionRetained {
                    path: path(),
                    reason: "unsupported publication intent schema".to_owned(),
                },
            ))
            .log_message(),
        ] {
            assert!(!message.contains(r"\\?\"), "{message}");
            assert!(message.contains(r"C:\"), "{message}");
        }
    }

    #[test]
    fn the_error_of_the_operating_system_is_found() {
        let bind = || HostServeError::Bind {
            address: ([127, 0, 0, 1], 80).into(),
            source: refused(),
        };
        let path = || Path::new("build").to_path_buf();
        let causes: [Box<dyn Error + Send + Sync>; 12] = [
            refused().into(),
            bind().into(),
            HostServeError::ProvidedListener(refused()).into(),
            HostServeError::Cleanup {
                operation: Box::new(bind()),
                cleanup: RuntimeError::UnexpectedEof,
            }
            .into(),
            HostServeError::Runtime(RuntimeError::Io(refused())).into(),
            RuntimeError::WorkerApplicationStdout(refused()).into(),
            RuntimeError::Protocol(WorkerProtocolError::Io(refused())).into(),
            PhpBuildError::Runtime(RuntimeError::Io(refused())).into(),
            PhpBuildError::Io {
                path: path(),
                source: refused(),
            }
            .into(),
            PhpBuildError::LicenseNotices(LicenseNoticesError::UnsafeRoot {
                path: path(),
                source: Some(refused()),
            })
            .into(),
            PhpBuildError::LicenseNotices(LicenseNoticesError::ReadDirectory {
                path: path(),
                source: refused(),
            })
            .into(),
            PhpBuildError::LicenseNotices(LicenseNoticesError::ReadNotice {
                path: path(),
                source: refused(),
            })
            .into(),
        ];

        for cause in causes {
            assert_eq!(
                system_error(cause.as_ref()).map(io::Error::kind),
                Some(io::ErrorKind::PermissionDenied),
                "{cause}"
            );
        }
        assert!(system_error(&RuntimeError::StartupTimeout).is_none());
    }

    #[test]
    fn a_worker_that_did_not_start_names_its_missing_directory() {
        let error = RuntimeError::WorkerNotStarted {
            program: "/build/worker".into(),
            missing_dir: Some("/app".into()),
            source: io::ErrorKind::NotFound.into(),
        };

        assert_eq!(
            worker_problem(&error).as_deref(),
            Some("Ripht could not start PHP worker /build/worker in /app: entity not found.")
        );
    }
}
