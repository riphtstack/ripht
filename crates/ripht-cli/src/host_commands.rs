//! Application host commands: `ripht serve`, `ripht ext`, and `ripht doctor`.
//!
//! - **`ripht serve`** checks Composer platform requirements, configures the
//!   router, INI settings, and optional function tracing, starts a PHP worker
//!   pool, logs each request and traced call tree, rolls workers on
//!   `SIGUSR1` / `SIGHUP`, and drains cleanly on `SIGINT` / `SIGTERM` (or
//!   escalates to a forced shutdown on a second signal).
//! - **`ripht ext list` / `ripht ext check`** lists extensions compiled into
//!   the selected PHP build or runs `composer check-platform-reqs --lock`.
//! - **`ripht doctor`** verifies that `ripht run`, `ripht serve`, and Cargo
//!   agree on the PHP build, checks Composer requirements, starts a scratch
//!   server on loopback, sends a live HTTP `GET` probe, and confirms the
//!   worker completes and shuts down cleanly. `ripht doctor --cargo` checks
//!   only the PHP prefix Cargo will statically link.

use std::error::Error;
use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ripht::advanced::build::BuildStoreError;
use ripht::advanced::extension::SignalStop;
use ripht::advanced::runtime::RuntimeError;
use ripht::advanced::serve::PhpBuildServer;
use ripht::advanced::serve::{
    HostRouterConfig, PoolConfig, ResolverConfig, RestartPolicy, RollSignal, ServePlan,
    ServeRequest, ServeResolver, StopSignal, StopSignals, WorkerCount,
};
use ripht::config::ConfigOverrides;
use ripht::extension::RegisteredExtensions;
use ripht::host::{FactReceiveError, FactSubscriber, HostFact, RequestCompletion};
use ripht::process::ObservedSignal;
use ripht::runtime::{BuiltExtensions, RuntimeProfile};
use ripht::{Config, RollRequest, ShutdownOutcome, ShutdownRequest, TracePatterns};
use ripht::{HostControl, ServeError, ServeErrorKind};
use ripht::{PhpBuild, PhpBuildError};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_subscriber::EnvFilter;

use crate::handoff::Worker;
use crate::locations::{config_builder, home_problem, served_store_path, settings_problem};
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, Source, is_env_enabled};

mod doctor_builds;
mod request_log;
use crate::{
    DoctorArgs, ExtArgs, ExtCommand, JsonAlreadyRendered, LogFormat, ServeArgs, composer,
    emit_json_response, render_problem,
};
use doctor_builds::DoctorBuilds;

/// Maximum HTTP request body accepted by `ripht serve` (128 MiB).
///
/// Kept separate from the response buffer ceiling so upload and response
/// limits can evolve independently.
const REQUEST_BODY_LIMIT: usize = 128 * 1024 * 1024;
const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Startup timeout for each worker process (the first launch after installing
/// a build can be slow on macOS while the OS verifies the binary).
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Duration of one watchdog window while `ripht doctor` shuts down its scratch
/// server.
const PROBE_CLEANUP_WATCHDOG: Duration = Duration::from_secs(5);
/// Number of watchdog windows `ripht doctor` waits for scratch-server cleanup:
/// first on the initial forced shutdown, second on an escalated re-request.
const PROBE_CLEANUP_WINDOWS: u32 = 2;
/// Total cleanup time `ripht doctor` allows. Messages name this, not a single
/// window: nothing stops at 5 seconds.
const PROBE_CLEANUP_BUDGET: Duration =
    match PROBE_CLEANUP_WATCHDOG.checked_mul(PROBE_CLEANUP_WINDOWS) {
        Some(budget) => budget,
        None => PROBE_CLEANUP_WATCHDOG,
    };

#[derive(Debug, Serialize)]
struct ExtensionListReport<'a> {
    extensions: &'a BuiltExtensions,
}

#[derive(Debug, Serialize)]
struct ComposerCheckReport<'a> {
    composer: &'a composer::ComposerReport,
}

#[derive(Debug, Serialize)]
struct DoctorReport<'a> {
    builds: &'a DoctorBuilds,
    profile: &'a RuntimeProfile,
    composer: &'a composer::ComposerReport,
    worker_startup: &'static str,
    worker_error: Option<&'a str>,
    application_probe: ApplicationProbeReport<'a>,
}

#[derive(Debug, Serialize)]
struct ApplicationProbeReport<'a> {
    path: &'a str,
    outcome: &'static str,
    status: Option<u16>,
    phase: Option<ProbePhase>,
    observed_status: Option<u16>,
    report_status: Option<u16>,
    error: Option<&'a str>,
    /// How the probe's own scratch host was retired. Reported beside the
    /// verdict rather than folded into it: teardown latency is not a statement
    /// about the application under test.
    cleanup: Option<&'static str>,
    cleanup_ms: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct ServeErrorRendered;

impl std::fmt::Display for ServeErrorRendered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("serve error was emitted through the configured logger")
    }
}

impl Error for ServeErrorRendered {}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProbePhase {
    PhpVersion,
    Resolver,
    WorkerCommand,
    WorkerStartup,
    Request,
    Response,
    Cleanup,
}

#[derive(Debug)]
struct ProbeFailure {
    phase: ProbePhase,
    message: String,
    observed_status: Option<u16>,
    report_status: Option<u16>,
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ProbeFailure {}

impl ProbeFailure {
    fn new(phase: ProbePhase, message: impl Into<String>) -> Self {
        Self {
            phase,
            message: message.into(),
            observed_status: None,
            report_status: None,
        }
    }

    fn with_statuses(mut self, observed_status: Option<u16>, report_status: Option<u16>) -> Self {
        self.observed_status = observed_status;
        self.report_status = report_status;
        self
    }

    fn debug(mut self, error: impl Display) -> Self {
        if is_env_enabled("RIPHT_DEBUG") {
            self.message.push_str(&format!(" {error}"));
        }
        self
    }
}

impl ServeArgs {
    pub(crate) fn config_overrides(&self) -> ConfigOverrides {
        let mut overrides = ConfigOverrides::default();
        overrides.public_root = self.public.clone();
        overrides.front_controller = self.front_controller.clone();
        overrides.build_store = self.build_store.clone();
        overrides.address = self.address.clone();
        overrides.workers = self.workers;
        overrides.write_timeout = self.write_timeout;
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
    Ok(config_builder(app_root, config_file)?
        .cli(overrides)
        .build()?)
}

fn init_observability(
    log_format: LogFormat,
    log_level: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let stderr_is_terminal = std::io::stderr().is_terminal();
    let format = resolve_log_format(log_format, stderr_is_terminal);
    let filter = match log_level {
        Some(level) => parse_log_filter(level)?,
        None => match std::env::var("RUST_LOG") {
            Ok(level) => parse_log_filter(&level)?,
            Err(std::env::VarError::NotPresent) => EnvFilter::new("info"),
            Err(error) => return Err(std::io::Error::other(error.to_string()).into()),
        },
    };

    match format {
        LogFormat::Auto => unreachable!("auto log format is resolved before subscriber setup"),
        LogFormat::Compact => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_ansi(stderr_is_terminal)
            .compact()
            .try_init()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        LogFormat::Json => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .json()
            .flatten_event(true)
            .with_current_span(false)
            .with_span_list(false)
            .try_init()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
    }

    Ok(())
}

fn parse_log_filter(value: &str) -> Result<EnvFilter, std::io::Error> {
    EnvFilter::try_new(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))
}

fn resolve_log_format(format: LogFormat, stderr_is_terminal: bool) -> LogFormat {
    match format {
        LogFormat::Auto if stderr_is_terminal => LogFormat::Compact,
        LogFormat::Auto => LogFormat::Json,
        format => format,
    }
}

pub(crate) fn run_ext(args: ExtArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    match args.command {
        ExtCommand::List(args) => {
            let report =
                |phase, problem| render_problem(args.json, CommandName::ExtList, phase, problem);
            let mut overrides = ConfigOverrides::default();
            overrides.build_store = args.build_store;
            let config =
                resolve_config(Path::new("."), config_file, overrides).map_err(|error| {
                    report(Some(ProblemPhase::Config), settings_problem(error.as_ref()))
                })?;
            let bundle = load_config_runtime(&config, !args.json).map_err(|error| {
                report(
                    None,
                    error.with_code(CliProblemCode::BuildLoadFailed.as_str()),
                )
            })?;
            if args.json {
                emit_json_response(
                    CommandName::ExtList,
                    true,
                    Some(ExtensionListReport {
                        extensions: bundle.metadata().extensions(),
                    }),
                    None,
                )?;
            } else {
                crate::write_stdout(|stdout| {
                    for extension in bundle.metadata().extensions() {
                        let sources = extension
                            .sources()
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let version = extension
                            .version()
                            .map_or_else(String::new, |version| format!(" {version}"));
                        writeln!(
                            stdout,
                            "{} ({sources}) {}{version}",
                            extension.name(),
                            extension.origin()
                        )?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        }
        ExtCommand::Check(args) => {
            let report =
                |phase, problem| render_problem(args.json, CommandName::ExtCheck, phase, problem);
            let app = args
                .app
                .canonicalize()
                .map_err(|error| report(None, application_problem(&args.app, &error)))?;
            let mut overrides = ConfigOverrides::default();
            overrides.build_store = args.build_store;
            let config = resolve_config(&app, config_file, overrides).map_err(|error| {
                report(Some(ProblemPhase::Config), settings_problem(error.as_ref()))
            })?;
            let bundle = load_config_runtime(&config, !args.json).map_err(|error| {
                report(
                    None,
                    error.with_code(CliProblemCode::BuildLoadFailed.as_str()),
                )
            })?;
            let report = composer::check(&app, &bundle, args.composer.as_deref(), args.dev);
            render_composer_check(&report, &app, args.json)
        }
    }
}

fn application_problem(path: &Path, error: &io::Error) -> Problem {
    Problem::io(
        "application_unavailable",
        format!("Ripht couldn't open '{}'.", path.display()),
        error,
    )
}

pub(crate) fn bundle_problem(error: &PhpBuildError) -> Problem {
    Problem::from_library(error).expect("registered PHP build error")
}

fn missing_build() -> Problem {
    let branch = ripht_runtime_manifest::PhpRelease::parse(ripht::execution::PHP_VERSION)
        .expect("the linked PHP release passed the build contract")
        .branch();
    Problem::reported(
        CliProblemCode::BuildLoadFailed.as_str(),
        "No PHP build is ready to use.",
    )
    .next_build(["ripht", "use", branch.as_str()])
}

fn load_config_runtime(config: &Config, announce: bool) -> Result<PhpBuild, Box<Problem>> {
    use ripht::config::PhpSelection;
    let selection = crate::handoff::select_php(config)?;
    let store = served_store_path(config).map_err(|error| Box::new(home_problem(&error)))?;
    let lease = match selection {
        PhpSelection::FallbackBuiltin => {
            let executable = std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .map_err(|error| {
                    Box::new(Problem::io(
                        "php_executable_missing",
                        "Ripht couldn't find its executable.",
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
        Some(lease) => PhpBuild::by_id(&store, lease.build_id())
            .map_err(|error| Box::new(bundle_problem(&error))),
        None => load_current_runtime(&store),
    }
}

fn load_worker_runtime(worker: &Worker) -> Result<PhpBuild, Box<Problem>> {
    PhpBuild::by_id(worker.store(), worker.generation())
        .map_err(|error| Box::new(bundle_problem(&error)))
}

fn load_current_runtime(store: &Path) -> Result<PhpBuild, Box<Problem>> {
    PhpBuild::current(store).map_err(|error| {
        let problem = match &error {
            PhpBuildError::Io { path, source }
                if path == store && source.kind() == io::ErrorKind::NotFound =>
            {
                missing_build()
            }
            PhpBuildError::Lease(
                BuildStoreError::NoCurrentBuild
                | BuildStoreError::CurrentUnusable { .. }
                | BuildStoreError::BuildMissing { .. },
            ) => missing_build(),
            _ => bundle_problem(&error),
        };
        Box::new(problem.debug(&error))
    })
}

fn application_resolver_config(
    document_root: &Path,
    front_controller: &Path,
) -> Result<ResolverConfig, Box<Problem>> {
    validate_relative_cli_path(document_root, "--public")?;
    let entry_script = front_controller
        .strip_prefix(document_root)
        .unwrap_or(front_controller);
    validate_relative_cli_path(entry_script, "--front-controller")?;

    let mut config = ResolverConfig::default();
    config.public_root = document_root.to_path_buf();
    config.front_controller = front_controller.to_path_buf();
    config.index = vec![slash_path(entry_script), "index.html".to_string()];

    Ok(config)
}

fn validate_relative_cli_path(path: &Path, flag: &str) -> Result<(), Box<Problem>> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(Box::new(Problem::reported(
            "application_path_invalid",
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
            "application_path_invalid",
            format!("{flag} needs a path inside the application directory."),
        )));
    }

    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn validate_probe_path(path: &str) -> Result<(), Box<Problem>> {
    if !path.starts_with('/') || path.contains(['?', '\\']) {
        return Err(Box::new(Problem::reported(
            "probe_path_invalid",
            "Use a path starting with / and omit the query string in --probe-path.",
        )));
    }
    Ok(())
}

pub(crate) fn cargo_doctor(args: DoctorArgs) -> Result<(), Box<dyn Error>> {
    doctor_builds::cargo_doctor(args.manifest_path.as_deref(), args.json)
}

pub(crate) fn run_doctor(
    args: DoctorArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    worker: Option<&Worker>,
) -> Result<(), Box<dyn Error>> {
    let failed = |phase, problem: Problem| {
        render_problem(
            args.json,
            CommandName::Doctor,
            Some(phase),
            problem.with_code("preflight_failed"),
        )
    };
    let app = args.app.canonicalize().map_err(|error| {
        failed(
            ProblemPhase::Application,
            application_problem(&args.app, &error),
        )
    })?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| failed(ProblemPhase::Config, settings_problem(error.as_ref())))?;
    let bundle = match worker {
        Some(worker) => load_worker_runtime(worker),
        None => {
            let store = served_store_path(&config)
                .map_err(|error| failed(ProblemPhase::Config, home_problem(&error)))?;
            load_current_runtime(&store)
        }
    }
    .map_err(|error| failed(ProblemPhase::Build, *error))?;
    validate_probe_path(&args.probe_path)
        .map_err(|error| failed(ProblemPhase::ProbePath, *error))?;
    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())
            .map_err(|error| failed(ProblemPhase::Resolver, *error))?;
    let builds = DoctorBuilds::inspect(&config, config_file, &bundle, worker);
    let composer = composer::check(&app, &bundle, args.composer.as_deref(), args.dev);
    let probe = probe_application(ProbeRequest {
        app: &app,
        bundle: &bundle,
        worker,
        app_config: &config,
        resolver_config: &resolver_config,
        extensions,
        probe_path: args.probe_path.as_str(),
        child_entry: args.child_entry.as_deref(),
    });
    let worker_error = probe
        .as_ref()
        .err()
        .filter(|error| {
            matches!(
                error.phase,
                ProbePhase::WorkerCommand | ProbePhase::WorkerStartup
            )
        })
        .map(|error| error.message.as_str());
    let application_probe_error = probe.as_ref().err().map(|error| error.message.as_str());
    let healthy = builds.healthy() && composer.is_satisfied() && probe.is_ok();
    let worker_startup = match probe.as_ref() {
        Ok(_) => "ok",
        Err(error) if matches!(error.phase, ProbePhase::WorkerStartup) => "failed",
        Err(_) => "not_run",
    };
    let application_probe = match &probe {
        Ok(outcome) => ApplicationProbeReport {
            path: args.probe_path.as_str(),
            outcome: "ok",
            status: Some(outcome.http_status),
            phase: None,
            observed_status: None,
            report_status: None,
            error: None,
            cleanup: Some(outcome.cleanup.label()),
            cleanup_ms: Some(elapsed_millis(outcome.cleanup.elapsed())),
        },
        Err(error) => ApplicationProbeReport {
            path: args.probe_path.as_str(),
            outcome: "failed",
            status: None,
            phase: Some(error.phase),
            observed_status: error.observed_status,
            report_status: error.report_status,
            error: Some(error.message.as_str()),
            cleanup: None,
            cleanup_ms: None,
        },
    };
    let data = DoctorReport {
        builds: &builds,
        profile: bundle.metadata(),
        composer: &composer,
        worker_startup,
        worker_error,
        application_probe,
    };
    let failure = if !composer.is_satisfied() {
        Some(composer_problem(&composer, &app, true).with_code("doctor_failed"))
    } else if let Some(error) = application_probe_error {
        Some(Problem::reported(
            "doctor_failed",
            format!("Ripht couldn't finish the application check. {error}"),
        ))
    } else if !builds.healthy() {
        Some(
            Problem::reported("doctor_failed", "The PHP build checks did not agree.")
                .next(["ripht", "use"]),
        )
    } else {
        None
    };
    if args.json {
        emit_json_response(
            CommandName::Doctor,
            healthy,
            Some(data),
            failure.as_ref().map(Problem::json),
        )?;
        if !healthy {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if let Some(problem) = failure {
        let _ = writeln!(io::stderr().lock(), "{}", builds.text());
        return Err(Box::new(problem));
    } else {
        crate::write_stdout(|stdout| {
            writeln!(stdout, "{}", builds.text())?;
            writeln!(
                stdout,
                "OK. PHP started and the application answered the test request."
            )?;
            if let Ok(ProbeOutcome {
                cleanup: cleanup @ ProbeCleanup::Delayed(_),
                ..
            }) = probe
            {
                writeln!(stdout, "Warning: {}", cleanup_delay_notice(cleanup))?;
            }
            if is_env_enabled("RIPHT_DEBUG") {
                writeln!(stdout, "{}", profile_message(bundle.metadata()))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Runs `ripht serve`, logging any startup or runtime failure through the
/// configured tracing subscriber.
pub(crate) fn serve(
    args: ServeArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    worker: Option<&Worker>,
) -> Result<ExitCode, Box<dyn Error>> {
    init_observability(args.log_format, args.log_level.as_deref()).map_err(|error| {
        Problem::reported("logging_invalid", "Check --log-level or RUST_LOG.").debug(error)
    })?;

    match run_serve(args, config_file, extensions, worker) {
        Ok(None) => Ok(ExitCode::SUCCESS),
        #[cfg(unix)]
        Ok(Some(stop)) => Err(Box::new(crate::run::SignalExit(stop))),
        // Interrupted while its workers started: Windows has no signal to end by.
        #[cfg(windows)]
        Ok(Some(_)) => Ok(ExitCode::SUCCESS),
        Err(error) => {
            tracing::error!(
                target: "ripht::server",
                event = "server.error",
                error_code = "serve_failed",
                reason_code = error.code(),
                error = %error.log_message(),
                "ripht serve failed"
            );
            Err(Box::new(ServeErrorRendered))
        }
    }
}

fn run_serve(
    args: ServeArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    worker: Option<&Worker>,
) -> Result<Option<SignalStop>, Box<Problem>> {
    let started = Instant::now();
    let app = args
        .app
        .canonicalize()
        .map_err(|error| Box::new(application_problem(&args.app, &error)))?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| Box::new(settings_problem(error.as_ref())))?;
    // The bundle holds the generation's lease, so it must stay in scope until
    // the server has stopped.
    let bundle = match worker {
        Some(worker) => load_worker_runtime(worker),
        None => load_current_runtime(
            &served_store_path(&config).map_err(|error| Box::new(home_problem(&error)))?,
        ),
    }?;
    tracing::info!(
        target: "ripht::server",
        event = "server.build_checked",
        php_version = bundle.metadata().php_version(),
        duration_ms = elapsed_millis(started.elapsed()),
        "checked PHP build {}",
        bundle.metadata().php_version()
    );
    let composer = composer::check(&app, &bundle, args.composer.as_deref(), args.dev);
    if !composer.is_satisfied() {
        return Err(Box::new(composer_problem(&composer, &app, false)));
    }
    tracing::info!(
        target: "ripht::server",
        event = "server.composer_checked",
        status = composer.summary(),
        duration_ms = elapsed_millis(started.elapsed()),
        "Composer check: {}",
        composer.summary()
    );

    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())?;
    let address: SocketAddr = config.address().parse().map_err(|error| {
        Box::new(
            Problem::reported(
                "serve_address_invalid",
                "Use an IP address and port for --address.",
            )
            .debug(error),
        )
    })?;
    let workers = config.workers();
    let mut server = application_server(
        &app,
        &bundle,
        &config,
        resolver_config,
        host_pool_config(workers).map_err(|error| {
            Problem::with_debug(
                "serve_workers_invalid",
                "Ripht couldn't configure the requested PHP workers.",
                error.as_ref(),
            )
        })?,
        extensions,
    )
    .bind(address)
    .drain_workers_on_signal();
    if let Some(timeout) = config.write_timeout() {
        server = server.write_timeout(timeout);
    }
    if let Some(entry) = args.child_entry.as_deref() {
        ensure_child_autoload(&app, entry)?;
        server = server.child_entry(entry);
    }
    check_fork_ini(
        &app,
        &server,
        worker,
        bundle.metadata().php_version(),
        args.child_entry.as_deref(),
    )?;
    let traced = !config.trace_includes().is_empty() || !config.trace_excludes().is_empty();
    server = server.function_tracing(traced);
    if traced {
        server = server.trace_patterns(TracePatterns::from_lists(
            config.trace_includes().to_vec(),
            config.trace_excludes().to_vec(),
        ));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            Box::new(Problem::io(
                "serve_start_failed",
                "Ripht couldn't start the web server.",
                &error,
            ))
        })?;
    runtime.block_on(async move {
        let signal_error = |error: io::Error| {
            Box::new(Problem::io(
                "serve_start_failed",
                "Ripht couldn't listen for shutdown signals.",
                &error,
            ))
        };
        let mut signals = StopSignals::new().map_err(signal_error)?;
        let mut roll = RollSignal::new().map_err(signal_error)?;

        // Marks the start of worker startup: on macOS a worker binary new to the
        // machine is assessed on its first run, so the gap to `server.ready` can
        // reach the worker startup timeout.
        tracing::info!(
            target: "ripht::server",
            event = "server.starting",
            workers = workers.get(),
            duration_ms = elapsed_millis(started.elapsed()),
            "ripht starting {} worker(s)",
            workers.get()
        );
        let (cancel_start, cancelled) = tokio::sync::watch::channel(false);
        let startup = server.start_with_cancellation(cancelled);
        tokio::pin!(startup);
        let startup_error =
            |error: ServeError| Box::new(serve_problem(&error, bundle.metadata().php_version()));
        let mut server = 'startup: {
            let signal = tokio::select! {
                biased;
                signal = signals.recv() => match signal {
                    StopSignal::Interrupt => ObservedSignal::Interrupt,
                    #[cfg(unix)]
                    StopSignal::Terminate => ObservedSignal::Terminate,
                    #[cfg(windows)]
                    StopSignal::Close => ObservedSignal::Interrupt,
                },
                result = &mut startup => break 'startup result.map_err(startup_error)?,
            };
            let stop = SignalStop {
                signal,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            cancel_start.send_replace(true);
            match startup.await {
                Ok(server) => {
                    let request = ShutdownRequest::forced(Some("startup interrupted".to_owned()));
                    server.shutdown(request).await.map_err(startup_error)?;
                }
                Err(error) if error.kind() == ServeErrorKind::WorkerCleanup => {
                    return Err(startup_error(error));
                }
                Err(_) => {}
            }
            return Ok(Some(stop));
        };
        let local_address = server.local_address();
        let control = server.control();
        let (stop_log, log_stopped) = tokio::sync::oneshot::channel();
        let facts = server
            .take_startup_facts()
            .expect("nothing else takes the startup facts");
        let request_log = tokio::spawn(request_log::log_requests(facts, log_stopped));
        tracing::info!(
            target: "ripht::server",
            event = "server.ready",
            address = %local_address,
            workers = workers.get(),
            duration_ms = elapsed_millis(started.elapsed()),
            "ripht listening on {local_address}"
        );
        let completion = server.wait();
        tokio::pin!(completion);
        let outcome = 'serve: {
            let signal = loop {
                tokio::select! {
                    biased;
                    result = &mut completion => break 'serve result,
                    signal = signals.recv() => break signal,
                    () = roll.recv() => roll_workers_in_background(&control),
                }
            };

            let stop_error = |error: ServeError| {
                Problem::with_debug(
                    "serve_stop_failed",
                    "Ripht couldn't stop the web server.",
                    &error,
                )
            };
            control
                .request_shutdown(signal.shutdown_request())
                .await
                .map_err(stop_error)?;

            tokio::select! {
                biased;
                result = &mut completion => break 'serve result,
                _ = signals.recv() => {}
            }
            let forced = ShutdownRequest::forced(Some("second server signal".to_owned()));
            let snapshot = control.request_shutdown(forced).await.map_err(stop_error)?;
            tracing::info!(
                target: "ripht::server",
                event = "server.forced_shutdown",
                reason = snapshot.reason.as_deref(),
                "ripht forcing shutdown after a second signal"
            );
            completion.await
        };
        let _ = stop_log.send(());
        let _ = request_log.await;
        let outcome = outcome
            .map_err(|error| Box::new(serve_problem(&error, bundle.metadata().php_version())))?;

        let abandoned = outcome.abandoned_request_ids.len();
        if abandoned != 0 {
            let requests = if abandoned == 1 {
                "request"
            } else {
                "requests"
            };
            return Err(Box::new(Problem::reported(
                "serve_requests_abandoned",
                format!("Ripht stopped before {abandoned} queued {requests} could run."),
            )));
        }
        Ok(None)
    })
}

/// Replaces workers one at a time in a background task so a `SIGINT` or
/// `SIGTERM` during a rolling reload still drains cleanly.
fn roll_workers_in_background(control: &HostControl) {
    let control = control.clone();
    tokio::spawn(async move {
        match control.roll_workers(RollRequest::default()).await {
            Ok(outcome) => tracing::info!(
                target: "ripht::server",
                event = "server.workers_rolled",
                replaced = outcome.replaced(),
                retired = outcome.retired(),
                stopped_by_policy = outcome.stopped_by_policy(),
                duration_ms = u64::try_from(outcome.elapsed().as_millis()).unwrap_or(u64::MAX),
                "ripht replaced {} worker(s)",
                outcome.replaced()
            ),
            Err(error) => tracing::warn!(
                target: "ripht::server",
                event = "server.roll_failed",
                error = %error,
                "ripht couldn't replace its workers: {error}"
            ),
        }
    });
}

/// Builds the [`PhpBuildServer`] shared by `ripht serve` and `ripht doctor`.
///
/// Requires workers to announce `extensions` so only a matching worker binary
/// starts. Clones `bundle` for the builder while the caller keeps the original
/// lease alive for the server's lifetime.
fn application_server(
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
        .extensions(extensions)
        .resolver(resolver)
        .router_config(HostRouterConfig::new(
            NonZeroUsize::new(REQUEST_BODY_LIMIT).expect("nonzero body limit"),
        ))
}

fn ensure_child_autoload(app: &Path, entry: &str) -> Result<(), Box<Problem>> {
    if crate::run::directory_child_boot(app, entry).is_some() {
        return Ok(());
    }
    Err(Box::new(
        Problem::reported(
            "child_autoload_missing",
            format!(
                "No vendor/autoload.php was found for --child-entry {entry}. Run composer install first."
            ),
        )
        .next(["composer", "install"]),
    ))
}

/// Verifies on Unix that `[php.ini]` entries fit within the 2,048-byte limit
/// passed to forked PHP children when `--child-entry` is set.
#[cfg(unix)]
fn check_fork_ini(
    app: &Path,
    server: &PhpBuildServer,
    worker: Option<&Worker>,
    selected: &str,
    child_entry: Option<&str>,
) -> Result<(), Box<Problem>> {
    let Some(entry) = child_entry else {
        return Ok(());
    };
    if crate::run::directory_child_boot(app, entry).is_none() {
        return Ok(());
    }
    match server.fits_child_ini(worker.and_then(Worker::php_binary)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(Problem::reported(
            "serve_php_ini_too_long",
            "The [php.ini] entries are too long: a PHP worker hands them to the processes it forks, and with its own settings they must fit in 2,048 bytes.",
        ))),
        Err(error) => Err(Box::new(serve_problem(&error, selected))),
    }
}

#[cfg(windows)]
fn check_fork_ini(
    _app: &Path,
    _server: &PhpBuildServer,
    _worker: Option<&Worker>,
    _selected: &str,
    _child_entry: Option<&str>,
) -> Result<(), Box<Problem>> {
    Ok(())
}

fn host_pool_config(workers: NonZeroU32) -> Result<PoolConfig, Box<dyn Error>> {
    let builder = PoolConfig::builder(WorkerCount::Fixed(workers))
        .queue(NonZeroU32::new(128).expect("nonzero queue"))
        .max_requests(NonZeroU32::new(1_000_000).expect("nonzero request limit"))
        .request_timeout(Duration::from_secs(30))
        .startup_timeout(WORKER_STARTUP_TIMEOUT)
        .shutdown_grace(Duration::from_secs(5))
        .restart(RestartPolicy::OnCrash);
    // The CLI test worker answers only an executed worker's handshake.
    #[cfg(feature = "test-support")]
    let builder = if std::env::var_os("RIPHT_TEST_EXEC_WORKERS").is_some() {
        builder.process_model(ripht::ProcessModel::Exec)
    } else {
        builder
    };
    Ok(builder.build()?)
}

struct ProbeRequest<'a> {
    app: &'a Path,
    bundle: &'a PhpBuild,
    worker: Option<&'a Worker>,
    app_config: &'a Config,
    resolver_config: &'a ResolverConfig,
    extensions: &'a RegisteredExtensions,
    probe_path: &'a str,
    child_entry: Option<&'a str>,
}

fn probe_application(request: ProbeRequest<'_>) -> Result<ProbeOutcome, ProbeFailure> {
    let ProbeRequest {
        app,
        bundle,
        worker,
        app_config,
        resolver_config,
        extensions,
        probe_path,
        child_entry,
    } = request;
    let resolver = ServeResolver::new(app, resolver_config).map_err(|error| {
        ProbeFailure::new(
            ProbePhase::Resolver,
            "Check the application's public directory and PHP entry script.",
        )
        .debug(error)
    })?;
    let plan = resolver.resolve(&ServeRequest::get(probe_path));
    if !matches!(
        plan,
        ServePlan::PhpFrontController(_) | ServePlan::PhpScriptFile(_)
    ) {
        return Err(ProbeFailure::new(
            ProbePhase::Resolver,
            format!("GET {probe_path} did not select the configured PHP entry script"),
        ));
    }

    let config = host_pool_config(NonZeroU32::MIN).map_err(|error| {
        ProbeFailure::new(
            ProbePhase::WorkerCommand,
            "Ripht couldn't prepare the PHP test process.",
        )
        .debug(error)
    })?;
    let mut server = application_server(
        app,
        bundle,
        app_config,
        resolver_config.clone(),
        config,
        extensions,
    )
    .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
    if let Some(entry) = child_entry {
        ensure_child_autoload(app, entry)
            .map_err(|problem| ProbeFailure::new(ProbePhase::WorkerCommand, problem.to_string()))?;
        server = server.child_entry(entry);
    }
    check_fork_ini(
        app,
        &server,
        worker,
        bundle.metadata().php_version(),
        child_entry,
    )
    .map_err(|problem| ProbeFailure::new(ProbePhase::WorkerCommand, problem.to_string()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::WorkerCommand,
                format!("Ripht couldn't start the application check. [os] {error}"),
            )
        })?;
    runtime.block_on(async move {
        let server = server
            .start()
            .await
            .map_err(|error| probe_startup_failure(error, bundle.metadata().php_version()))?;
        let control = server.control();
        let mut facts = control.subscribe_facts();
        let operation = execute_probe_request(server.local_address(), probe_path, &mut facts).await;

        // Descendant teardown is deliberately not attempted here. The host's
        // worker lifecycle reads each worker's process tree while the worker is
        // alive and kills what survives it, so the scratch server below inherits
        // that for free. Repeating it here would be a second, divergent
        // forced-stop path in this binary, and it would have to be wrong: a
        // capture needs a live root, and by the time this cleanup runs the
        // worker is already dying.
        let cleanup = cleanup_probe_server(&control).await;

        match (operation, cleanup) {
            (Ok(http_status), Ok(cleanup)) => Ok(ProbeOutcome {
                http_status,
                cleanup,
            }),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(error)) => Err(ProbeFailure {
                phase: ProbePhase::Cleanup,
                message: error,
                observed_status: None,
                report_status: None,
            }),
            (Err(operation), Err(cleanup)) => Err(ProbeFailure {
                phase: operation.phase,
                message: format!("{operation}; {cleanup}"),
                observed_status: operation.observed_status,
                report_status: operation.report_status,
            }),
        }
    })
}

fn serve_problem(error: &ServeError, selected: &str) -> Problem {
    if error.kind() == ServeErrorKind::PhpVersionMismatch {
        return Problem::reported(
            "php_version_mismatch",
            format!(
                "The selected build uses PHP {selected}. This Ripht executable uses PHP {}.",
                ripht::execution::PHP_VERSION
            ),
        )
        .next_build(["ripht", "use"])
        .debug(error);
    }
    if let Some(source) = std::iter::successors(error.source(), |error| (*error).source())
        .find_map(|error| error.downcast_ref::<io::Error>())
    {
        let message = if source.kind() == io::ErrorKind::AddrInUse {
            "That address is already in use. Choose another port with --address."
        } else {
            "Ripht couldn't start or keep the web server running."
        };
        return Problem::io("serve_start_failed", message, source).debug(error);
    }
    if let Some(startup) =
        std::iter::successors(error.source(), |error| (*error).source()).find(|error| {
            matches!(
                error.downcast_ref::<RuntimeError>(),
                Some(RuntimeError::WorkerStartupFailed(_))
            )
        })
    {
        return Problem::reported("serve_worker_failed", format!("{startup}.")).debug(error);
    }
    if startup_timed_out(error) {
        return Problem::reported(
            "serve_worker_startup_timeout",
            format!(
                "A PHP worker wasn't ready within {} seconds. Start the server again: the first start after installing a PHP build can be slow.",
                WORKER_STARTUP_TIMEOUT.as_secs()
            ),
        )
        .debug(error);
    }
    if error.kind() == ServeErrorKind::WorkerNotReady {
        let branch = ripht_runtime_manifest::PhpRelease::parse(selected)
            .map_or_else(|| selected.to_owned(), |release| release.branch());
        let replacement = if cfg!(windows) {
            "`ripht setup --from <release-dir> --replace-existing`".to_owned()
        } else {
            format!("`ripht use {branch}` or rebuild it with `ripht build`")
        };
        return Problem::reported(
            "serve_worker_not_ready",
            format!(
                "A PHP worker ended before it was ready. If its PHP build was made by an earlier Ripht, replace it with {replacement}."
            ),
        )
        .debug(error);
    }
    let (code, message) = match error.kind() {
        ServeErrorKind::Application => (
            "serve_application_invalid",
            "Ripht couldn't open the PHP application. Check its public directory and entry script.",
        ),
        ServeErrorKind::RuntimeIdentityMismatch => (
            "serve_build_mismatch",
            "The application expects a different PHP build.",
        ),
        ServeErrorKind::Resolver => (
            "serve_resolver_invalid",
            "Check the public directory and the PHP entry script.",
        ),
        ServeErrorKind::PhpBuild | ServeErrorKind::PhpBuildPathNotUtf8 => (
            "serve_worker_unavailable",
            "Ripht couldn't open the executable for the selected PHP build.",
        ),
        ServeErrorKind::MissingBindAddress => (
            "serve_address_invalid",
            "Supply a listening address with --address.",
        ),
        ServeErrorKind::Extensions => (
            "serve_extensions_invalid",
            "Two application routes use the same address.",
        ),
        _ => (
            "serve_start_failed",
            "Ripht couldn't start or keep the web server running.",
        ),
    };
    let problem = Problem::reported(code, message).debug(error);
    if code == "serve_build_mismatch" {
        problem.next_build(["ripht", "use"])
    } else {
        problem
    }
}

fn startup_timed_out(error: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| (*error).source()).any(|error| {
        matches!(
            error.downcast_ref::<RuntimeError>(),
            Some(RuntimeError::StartupTimeout)
        )
    })
}

fn probe_startup_failure(error: ServeError, selected: &str) -> ProbeFailure {
    let phase = if error.kind() == ServeErrorKind::PhpVersionMismatch {
        ProbePhase::PhpVersion
    } else if error.kind().is_worker_command_failure() {
        ProbePhase::WorkerCommand
    } else {
        ProbePhase::WorkerStartup
    };
    ProbeFailure::new(phase, serve_problem(&error, selected).to_string())
}

/// Sends the probe request over loopback and checks the host's completion fact
/// against the HTTP status the client saw.
async fn execute_probe_request(
    address: SocketAddr,
    probe_path: &str,
    facts: &mut FactSubscriber,
) -> Result<u16, ProbeFailure> {
    let http_status = tokio::time::timeout(
        APPLICATION_PROBE_TIMEOUT,
        probe_exchange(address, probe_path),
    )
    .await
    .map_err(|_| {
        ProbeFailure::new(
            ProbePhase::Request,
            "application probe timed out before the HTTP response completed",
        )
    })??;

    let completion = tokio::time::timeout(APPLICATION_PROBE_TIMEOUT, request_completion(facts))
        .await
        .map_err(|_| {
            ProbeFailure::new(
                ProbePhase::Response,
                "PHP request completion did not arrive before the deadline",
            )
        })??;
    let Some(report) = completion.php else {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP worker ended before reporting request completion",
        ));
    };

    if !report.succeeded {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP execution did not complete successfully",
        ));
    }
    if report.aborted || report.timed_out {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP application probe response was aborted or timed out",
        ));
    }
    if !matches!(http_status, 200..=599) {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            format!("application probe returned unsupported status {http_status}"),
        )
        .with_statuses(Some(http_status), Some(report.status_code)));
    }
    if completion.status_code != http_status || report.status_code != http_status {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            format!(
                "application probe status mismatch: HTTP {http_status}, head {}, report {}",
                completion.status_code, report.status_code
            ),
        )
        .with_statuses(Some(completion.status_code), Some(report.status_code)));
    }

    Ok(http_status)
}

/// One `GET` over a fresh connection, read to its end; returns the status line's code.
async fn probe_exchange(address: SocketAddr, probe_path: &str) -> Result<u16, ProbeFailure> {
    let request_failed = |error: std::io::Error| {
        ProbeFailure::new(
            ProbePhase::Request,
            format!("Ripht couldn't send the test request. [os] {error}"),
        )
    };
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(request_failed)?;
    stream
        .write_all(
            format!("GET {probe_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .map_err(request_failed)?;

    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await.map_err(|error| {
        ProbeFailure::new(
            ProbePhase::Response,
            format!("Ripht couldn't read the test response. [os] {error}"),
        )
    })?;

    reply
        .strip_prefix(b"HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|digits| std::str::from_utf8(digits).ok())
        .and_then(|digits| digits.parse().ok())
        .ok_or_else(|| {
            ProbeFailure::new(
                ProbePhase::Response,
                "application probe response has no HTTP/1.1 status line",
            )
        })
}

/// Waits for the host's completion fact for the probe, the only request the
/// scratch server receives.
async fn request_completion(facts: &mut FactSubscriber) -> Result<RequestCompletion, ProbeFailure> {
    loop {
        match facts.receive().await {
            Ok(HostFact::RequestCompleted(completion)) => return Ok(completion),
            Ok(_) | Err(FactReceiveError::Lagged { .. }) => {}
            Err(_) => {
                return Err(ProbeFailure::new(
                    ProbePhase::Response,
                    "PHP worker ended before reporting request completion",
                ));
            }
        }
    }
}

/// What one watchdog window observed, with the host's own result types already
/// collapsed so the verdict can be decided — and tested — on its own.
enum CleanupWindow {
    Retired,
    Failed(String),
    Expired,
}

/// How the probe's own scratch host was retired.
///
/// Cleanup latency and application health are separate axes. `ripht doctor`
/// answers whether the operator's PHP application is wired correctly; a scratch
/// host that took longer than the first window but still retired every worker
/// leaked nothing and proves nothing about the application, so it is a reported
/// fact rather than a verdict.
#[derive(Clone, Copy, Debug)]
enum ProbeCleanup {
    /// Retired inside the first watchdog window.
    Prompt(Duration),
    /// Retired only after the escalated re-request, inside the full budget.
    Delayed(Duration),
}

impl ProbeCleanup {
    fn label(self) -> &'static str {
        match self {
            Self::Prompt(_) => "prompt",
            Self::Delayed(_) => "delayed",
        }
    }

    fn elapsed(self) -> Duration {
        match self {
            Self::Prompt(elapsed) | Self::Delayed(elapsed) => elapsed,
        }
    }
}

async fn cleanup_probe_server(control: &HostControl) -> Result<ProbeCleanup, String> {
    let started = tokio::time::Instant::now();
    let forced = ShutdownRequest::forced(Some("runtime doctor probe".to_string()));

    match cleanup_window(PROBE_CLEANUP_WATCHDOG, control.shutdown(forced)).await {
        CleanupWindow::Retired => return Ok(ProbeCleanup::Prompt(started.elapsed())),
        CleanupWindow::Failed(error) => return Err(cleanup_failed(started.elapsed(), &error)),
        CleanupWindow::Expired => {}
    }

    let _ = control
        .request_shutdown(ShutdownRequest::forced(Some(
            "runtime doctor probe watchdog".to_string(),
        )))
        .await;
    let escalated = cleanup_window(PROBE_CLEANUP_WATCHDOG, control.wait_stopped()).await;

    escalated_cleanup_verdict(escalated, started.elapsed())
}

async fn cleanup_window<E: Display>(
    window: Duration,
    shutdown: impl Future<Output = Result<ShutdownOutcome, E>>,
) -> CleanupWindow {
    match tokio::time::timeout(window, shutdown).await {
        Ok(Ok(_)) => CleanupWindow::Retired,
        Ok(Err(error)) => CleanupWindow::Failed(error.to_string()),
        Err(_) => CleanupWindow::Expired,
    }
}

/// Decides the verdict for the escalated second window.
///
/// `Retired` here means the host surrendered every worker inside the budget.
/// That is slow, not broken, and reporting it as an application failure gives
/// `ripht doctor` a nonzero exit for a healthy application.
fn escalated_cleanup_verdict(
    window: CleanupWindow,
    elapsed: Duration,
) -> Result<ProbeCleanup, String> {
    match window {
        CleanupWindow::Retired => Ok(ProbeCleanup::Delayed(elapsed)),
        CleanupWindow::Failed(error) => Err(cleanup_failed(elapsed, &error)),
        CleanupWindow::Expired => Err(cleanup_unfinished()),
    }
}

fn cleanup_failed(elapsed: Duration, error: &str) -> String {
    format!(
        "exact PHP worker cleanup failed after {} of the {}s budget ({PROBE_CLEANUP_WINDOWS} consecutive {}s watchdog windows): {error}",
        format_elapsed(elapsed),
        PROBE_CLEANUP_BUDGET.as_secs(),
        PROBE_CLEANUP_WATCHDOG.as_secs()
    )
}

fn cleanup_unfinished() -> String {
    format!(
        "exact PHP worker cleanup did not finish within the {}s budget ({PROBE_CLEANUP_WINDOWS} consecutive {}s watchdog windows)",
        PROBE_CLEANUP_BUDGET.as_secs(),
        PROBE_CLEANUP_WATCHDOG.as_secs()
    )
}

fn cleanup_delay_notice(cleanup: ProbeCleanup) -> String {
    format!(
        "probe host cleanup finished after {}, past the first {}s watchdog window but inside the {}s budget",
        format_elapsed(cleanup.elapsed()),
        PROBE_CLEANUP_WATCHDOG.as_secs(),
        PROBE_CLEANUP_BUDGET.as_secs()
    )
}

fn format_elapsed(elapsed: Duration) -> String {
    format!("{:.1}s", elapsed.as_secs_f64())
}

fn elapsed_millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Debug)]
struct ProbeOutcome {
    http_status: u16,
    cleanup: ProbeCleanup,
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

fn render_composer_check(
    report: &composer::ComposerReport,
    app: &Path,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let healthy = report.is_satisfied();
    let problem =
        (!healthy).then(|| composer_problem(report, app, true).with_code("composer_unsatisfied"));
    if json {
        emit_json_response(
            CommandName::ExtCheck,
            healthy,
            Some(ComposerCheckReport { composer: report }),
            problem.as_ref().map(Problem::json),
        )?;
        if !healthy {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if let Some(problem) = problem {
        return Err(Box::new(problem));
    } else {
        crate::write_stdout(|stdout| {
            writeln!(stdout, "Composer requirements {}", report.summary())
        })?;
    }
    Ok(())
}

fn composer_problem(
    report: &composer::ComposerReport,
    app: &Path,
    include_output: bool,
) -> Problem {
    use composer::ComposerFailureCode::{
        ExitNonzero, InvalidJson, LockMissing, NotFound, PathInvalid, SpawnFailed, Timeout,
    };
    let code = report.failure_code.unwrap_or(SpawnFailed);
    let message = match code {
        LockMissing => {
            "Generate composer.lock in the application directory before checking its PHP requirements."
        }
        NotFound => "Ripht couldn't find Composer. Install Composer or supply it with --composer.",
        PathInvalid => "Check the Composer executable or PHAR supplied with --composer.",
        SpawnFailed => "Ripht couldn't start Composer.",
        ExitNonzero => "This PHP build did not pass the Composer requirements check.",
        Timeout => "Composer took too long to check the PHP requirements.",
        InvalidJson => "Composer returned an unreadable requirements report.",
    };
    let mut problem = Problem::reported(code.as_str(), message);
    if code == ExitNonzero {
        if let Some(app) = app.to_str() {
            problem = problem.next(["ripht", "ext", "check", app]);
        }
        if include_output
            && let Some(text) = &report.error
            && !text.is_empty()
        {
            problem = problem.external(Source::Composer, text);
        }
    } else if include_output && let Some(error) = &report.error {
        problem = problem.debug(error);
    }
    problem
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Wrapped(RuntimeError);

    impl Display for Wrapped {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("worker startup failed")
        }
    }

    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn only_a_startup_timeout_in_the_chain_is_reported_as_one() {
        assert!(startup_timed_out(&Wrapped(RuntimeError::StartupTimeout)));
        assert!(!startup_timed_out(&Wrapped(RuntimeError::UnexpectedEof)));
    }

    #[test]
    fn auto_logging_is_compact_for_terminals_and_json_for_pipes() {
        assert!(matches!(
            resolve_log_format(LogFormat::Auto, true),
            LogFormat::Compact
        ));
        assert!(matches!(
            resolve_log_format(LogFormat::Auto, false),
            LogFormat::Json
        ));
        assert!(matches!(
            resolve_log_format(LogFormat::Json, true),
            LogFormat::Json
        ));
    }

    #[test]
    fn escalated_cleanup_completion_is_slow_rather_than_an_application_failure() {
        let elapsed = PROBE_CLEANUP_WATCHDOG + Duration::from_millis(1_200);

        assert!(matches!(
            escalated_cleanup_verdict(CleanupWindow::Retired, elapsed),
            Ok(ProbeCleanup::Delayed(reported)) if reported == elapsed
        ));
    }

    #[test]
    fn escalated_cleanup_that_never_finishes_still_fails() {
        assert!(escalated_cleanup_verdict(CleanupWindow::Expired, PROBE_CLEANUP_BUDGET).is_err());
        assert!(
            escalated_cleanup_verdict(
                CleanupWindow::Failed("worker refused".to_string()),
                PROBE_CLEANUP_BUDGET
            )
            .is_err()
        );
    }

    #[test]
    fn every_cleanup_message_names_the_enforced_budget() {
        let budget = format!("{}s budget", PROBE_CLEANUP_BUDGET.as_secs());
        let messages = [
            cleanup_unfinished(),
            cleanup_failed(PROBE_CLEANUP_BUDGET, "worker refused"),
            cleanup_delay_notice(ProbeCleanup::Delayed(PROBE_CLEANUP_WATCHDOG)),
        ];

        for message in messages {
            assert!(message.contains(&budget), "{message}");
        }
    }

    #[test]
    fn a_served_application_plan_is_never_a_development_server_plan() {
        let directory = tempfile::tempdir().expect("application");
        std::fs::create_dir(directory.path().join("public")).expect("public");
        std::fs::write(directory.path().join("public/index.php"), "<?php").expect("entry");
        let config =
            application_resolver_config(Path::new("public"), Path::new("public/index.php"))
                .expect("resolver config");
        let resolver = ServeResolver::new(directory.path(), &config).expect("resolver");

        let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/missing"))
        else {
            panic!("expected the front controller");
        };
        assert_eq!(plan.development, None);
    }

    #[test]
    fn log_level_rejects_invalid_filter_directives() {
        assert!(parse_log_filter("ripht::access=info").is_ok());
        assert!(parse_log_filter("ripht::access=not-a-level").is_err());
    }
}
