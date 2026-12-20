//! `ripht serve`, `ripht ext`, and `ripht doctor`: the commands that run an
//! application on a runtime generation from the runtime store.

use std::error::Error;
use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ripht::advanced::build::BuildStoreError;
use ripht::advanced::extension::SignalStop;
use ripht::advanced::runtime::RuntimeError;
use ripht::advanced::serve::ServeBuilder;
use ripht::advanced::serve::{
    HostRouterConfig, PoolConfig, ResolverConfig, RestartPolicy, ServePlan, ServeRequest,
    ServeResolver, WorkerCount, serve_directory,
};
use ripht::config::{ConfigBuilder, ConfigKey, ConfigOverrides, ConfigSource};
use ripht::extension::RegisteredExtensions;
use ripht::host::{FactReceiveError, FactSubscriber, HostFact, RequestCompletion};
use ripht::process::ObservedSignal;
use ripht::runtime::{BuiltExtensions, RuntimeProfileMetadata};
use ripht::{PhpBuild, PhpBuildError};
use ripht::{RiphtConfig, RollRequest, ShutdownOutcome, ShutdownRequest, TraceSelection};
use ripht::{ServeError, ServeErrorKind, ServerControl};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::handoff::Worker;
use crate::problem::{Problem, Source, enabled};

mod doctor_builds;
use crate::{
    DoctorArgs, ExtArgs, ExtCommand, JsonAlreadyRendered, LogFormat, ServeArgs, composer,
    emit_json_response, render_problem,
};
use doctor_builds::DoctorBuilds;

/// Largest request body this binary accepts.
///
/// Distinct from the response ceiling despite sharing a value: this bounds
/// what a client may upload, and the response limit bounds what PHP may
/// return. Naming it keeps a change to one from silently tracking the other.
const REQUEST_BODY_LIMIT: usize = 128 * 1024 * 1024;
const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a worker may take to become ready. The first start after a PHP
/// build is installed is the slowest.
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// One watchdog window over the probe host's own teardown.
const PROBE_CLEANUP_WATCHDOG: Duration = Duration::from_secs(5);
/// Windows the probe spends on teardown: the first waits on the forced
/// shutdown already in flight, the second on an escalated re-request.
const PROBE_CLEANUP_WINDOWS: u32 = 2;
/// Elapsed budget the probe actually enforces. Messages must name this, not a
/// single window, or an operator reads a five-second limit that does not exist.
const PROBE_CLEANUP_BUDGET: Duration =
    match PROBE_CLEANUP_WATCHDOG.checked_mul(PROBE_CLEANUP_WINDOWS) {
        Some(budget) => budget,
        None => PROBE_CLEANUP_WATCHDOG,
    };

#[derive(Debug, Serialize)]
struct ExtensionListData<'a> {
    extensions: &'a BuiltExtensions,
}

#[derive(Debug, Serialize)]
struct ComposerData<'a> {
    composer: &'a composer::ComposerReport,
}

#[derive(Debug, Serialize)]
struct DoctorData<'a> {
    builds: &'a DoctorBuilds,
    runtime: &'a RuntimeProfileMetadata,
    composer: &'a composer::ComposerReport,
    worker_startup: &'static str,
    worker_error: Option<&'a str>,
    application_probe: ApplicationProbeData<'a>,
}

#[derive(Debug, Serialize)]
struct ApplicationProbeData<'a> {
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
        if enabled("RIPHT_DEBUG") {
            self.message.push_str(&format!(" {error}"));
        }
        self
    }
}

impl ServeArgs {
    pub(crate) fn config_overrides(&self) -> ConfigOverrides {
        let mut overrides = ConfigOverrides::default();
        overrides.public_root = self.document_root.clone();
        overrides.entry_script = self.entry_script.clone();
        overrides.runtime_store = self.runtime_store.clone();
        overrides.address = self.addr.clone();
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
        overrides.public_root = self.document_root.clone();
        overrides.entry_script = self.entry_script.clone();
        overrides.runtime_store = self.runtime_store.clone();
        overrides
    }
}

pub(crate) fn resolve_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<RiphtConfig, Box<dyn Error>> {
    Ok(config_builder(app_root, config_file)?
        .cli(overrides)
        .build()?)
}

pub(crate) fn resolve_php_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<RiphtConfig, Box<dyn Error>> {
    Ok(config_builder(app_root, config_file)?
        .cli(overrides)
        .build_php_selection()?)
}

fn config_builder(app_root: &Path, config_file: Option<&Path>) -> io::Result<ConfigBuilder> {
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
            let report = |phase, problem| render_problem(args.json, "ext.list", phase, problem);
            let mut overrides = ConfigOverrides::default();
            overrides.runtime_store = args.runtime_store;
            let config = resolve_config(Path::new("."), config_file, overrides)
                .map_err(|error| report(Some("config"), settings_problem(error.as_ref())))?;
            let bundle = load_config_runtime(&config, !args.json)
                .map_err(|error| report(None, error.with_code("runtime_load_failed")))?;
            if args.json {
                emit_json_response(
                    "ext.list",
                    true,
                    Some(ExtensionListData {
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
            let report = |phase, problem| render_problem(args.json, "ext.check", phase, problem);
            let app = args
                .app
                .canonicalize()
                .map_err(|error| report(None, application_problem(&args.app, &error)))?;
            let mut overrides = ConfigOverrides::default();
            overrides.runtime_store = args.runtime_store;
            let config = resolve_config(&app, config_file, overrides)
                .map_err(|error| report(Some("config"), settings_problem(error.as_ref())))?;
            let bundle = load_config_runtime(&config, !args.json)
                .map_err(|error| report(None, error.with_code("runtime_load_failed")))?;
            let report = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
            render_composer_check(&report, &app, args.json)
        }
    }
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

fn application_problem(path: &Path, error: &io::Error) -> Problem {
    Problem::io(
        "application_unavailable",
        format!("Ripht couldn't open '{}'.", path.display()),
        error,
    )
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

pub(crate) fn bundle_problem(error: &PhpBuildError) -> Problem {
    Problem::from_library(error).expect("registered PHP build error")
}

fn missing_build() -> Problem {
    let branch = ripht_runtime_manifest::PhpRelease::parse(ripht::execution::PHP_VERSION)
        .expect("the linked PHP release passed the build contract")
        .branch();
    Problem::reported("runtime_load_failed", "No PHP build is ready to use.").next([
        "ripht",
        "use",
        branch.as_str(),
    ])
}

fn load_config_runtime(config: &RiphtConfig, announce: bool) -> Result<PhpBuild, Box<Problem>> {
    use ripht::config::PhpSelection;
    let selection = crate::handoff::select_php(config)?;
    let store = runtime_store_path(config).map_err(|error| Box::new(home_problem(&error)))?;
    let lease = match selection {
        PhpSelection::Builtin { explicit: false } => {
            let executable = std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .map_err(|error| {
                    Problem::from_os(
                        "php_executable_missing",
                        "Ripht couldn't find its executable.",
                        &error,
                    )
                })?;
            crate::bundled::install(&executable, config, announce)?
        }
        PhpSelection::Builtin { explicit: true } => None,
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
    validate_relative_cli_path(document_root, "--document-root")?;
    let entry_script = front_controller
        .strip_prefix(document_root)
        .unwrap_or(front_controller);
    validate_relative_cli_path(entry_script, "--entry-script")?;

    let mut config = ResolverConfig::default();
    config.public_root = document_root.to_path_buf();
    config.entry = front_controller.to_path_buf();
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
            "doctor",
            Some(phase),
            problem.with_code("preflight_failed"),
        )
    };
    let app = args
        .app
        .canonicalize()
        .map_err(|error| failed("application", application_problem(&args.app, &error)))?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| failed("config", settings_problem(error.as_ref())))?;
    let bundle = match worker {
        Some(worker) => load_worker_runtime(worker),
        None => {
            let store = runtime_store_path(&config)
                .map_err(|error| failed("config", home_problem(&error)))?;
            load_current_runtime(&store)
        }
    }
    .map_err(|error| failed("runtime", *error))?;
    validate_probe_path(&args.probe_path).map_err(|error| failed("probe_path", *error))?;
    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())
            .map_err(|error| failed("resolver", *error))?;
    let builds = DoctorBuilds::inspect(&config, config_file, &bundle, worker);
    let composer = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
    let probe = probe_application(
        &app,
        &bundle,
        worker,
        &config,
        &resolver_config,
        extensions,
        args.probe_path.as_str(),
    );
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
        Ok(outcome) => ApplicationProbeData {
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
        Err(error) => ApplicationProbeData {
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
    let data = DoctorData {
        builds: &builds,
        runtime: bundle.metadata(),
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
            "doctor",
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
            if enabled("RIPHT_DEBUG") {
                writeln!(stdout, "{}", profile_message(bundle.metadata()))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Runs `ripht serve`, reporting a failure through the logger it installs.
pub(crate) fn serve(
    args: ServeArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    worker: Option<&Worker>,
) -> Result<ExitCode, Box<dyn Error>> {
    init_observability(args.log_format, args.log_level.as_deref()).map_err(|error| {
        Problem::reported("logging_invalid", "Check RIPHT_LOG_LEVEL or RUST_LOG.").debug(error)
    })?;

    match run_serve(args, config_file, extensions, worker) {
        Ok(None) => Ok(ExitCode::SUCCESS),
        Ok(Some(stop)) => Err(Box::new(crate::run::SignalExit(stop))),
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
            &runtime_store_path(&config).map_err(|error| Box::new(home_problem(&error)))?,
        ),
    }?;
    tracing::info!(
        target: "ripht::server",
        event = "server.build_checked",
        php_version = bundle.metadata().php_version(),
        elapsed_ms = elapsed_millis(started.elapsed()),
        "checked PHP build {}",
        bundle.metadata().php_version()
    );
    let composer = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
    if !composer.is_satisfied() {
        return Err(Box::new(composer_problem(&composer, &app, false)));
    }
    tracing::info!(
        target: "ripht::server",
        event = "server.composer_checked",
        status = composer.summary(),
        elapsed_ms = elapsed_millis(started.elapsed()),
        "Composer check: {}",
        composer.summary()
    );

    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())?;
    let address: SocketAddr = config.address().parse().map_err(|error| {
        Box::new(
            Problem::reported(
                "serve_address_invalid",
                "Use an IP address and port for --addr.",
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
    check_fork_ini(&app, &server, worker, bundle.metadata().php_version())?;
    let traced = !config.trace_includes().is_empty() || !config.trace_excludes().is_empty();
    server = server.function_tracing(traced);
    if traced {
        server = server.trace_selection(TraceSelection::new(
            config.trace_includes().to_vec(),
            config.trace_excludes().to_vec(),
        ));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            Problem::from_os(
                "serve_start_failed",
                "Ripht couldn't start the web server.",
                &error,
            )
        })?;
    runtime.block_on(async move {
        let signal_error = |error: io::Error| {
            Problem::from_os(
                "serve_start_failed",
                "Ripht couldn't listen for shutdown signals.",
                &error,
            )
        };
        let mut interrupt = signal(SignalKind::interrupt()).map_err(signal_error)?;
        let mut terminate = signal(SignalKind::terminate()).map_err(signal_error)?;
        let mut hangup = signal(SignalKind::hangup()).map_err(signal_error)?;

        // Marks the start of worker startup: on macOS a worker binary new to the
        // machine is assessed on its first run, so the gap to `server.ready` can
        // reach the worker startup timeout.
        tracing::info!(
            target: "ripht::server",
            event = "server.starting",
            workers = workers.get(),
            elapsed_ms = elapsed_millis(started.elapsed()),
            "ripht starting {} worker(s)",
            workers.get()
        );
        let (cancel_start, cancelled) = tokio::sync::watch::channel(false);
        let startup = server.start_with_cancellation(cancelled);
        tokio::pin!(startup);
        let startup_error =
            |error: ServeError| Box::new(serve_problem(&error, bundle.metadata().php_version()));
        let server = 'startup: {
            let signal = tokio::select! {
                biased;
                _ = interrupt.recv() => ObservedSignal::Interrupt,
                _ = terminate.recv() => ObservedSignal::Terminate,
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
        tracing::info!(
            target: "ripht::server",
            event = "server.ready",
            address = %local_address,
            workers = workers.get(),
            elapsed_ms = elapsed_millis(started.elapsed()),
            "ripht listening on {local_address}"
        );
        let completion = server.wait();
        tokio::pin!(completion);
        let outcome = 'serve: {
            loop {
                tokio::select! {
                    biased;
                    result = &mut completion => break 'serve result,
                    _ = interrupt.recv() => break,
                    _ = terminate.recv() => break,
                    _ = hangup.recv() => roll_workers_in_background(&control),
                }
            }

            let stop_error = |error: ServeError| {
                Problem::with_debug(
                    "serve_stop_failed",
                    "Ripht couldn't stop the web server.",
                    &error,
                )
            };
            let graceful = ShutdownRequest::graceful()
                .reason("server signal")
                .drain(Duration::from_secs(5))
                .deadline(Duration::from_secs(10))
                .build()
                .map_err(|error| {
                    Problem::with_debug(
                        "serve_stop_failed",
                        "Ripht couldn't prepare to stop the web server.",
                        &error,
                    )
                })?;
            control
                .request_shutdown(graceful)
                .await
                .map_err(stop_error)?;

            tokio::select! {
                biased;
                result = &mut completion => break 'serve result,
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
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
        }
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

/// Replaces every worker one at a time in a task of its own, so a SIGINT or
/// SIGTERM during the roll still drains.
fn roll_workers_in_background(control: &ServerControl) {
    let control = control.clone();
    tokio::spawn(async move {
        match control.roll_workers(RollRequest::default()).await {
            Ok(outcome) => tracing::info!(
                target: "ripht::server",
                event = "server.workers_rolled",
                replaced = outcome.replaced(),
                retired = outcome.retired(),
                stopped_by_policy = outcome.stopped_by_policy(),
                elapsed_ms = u64::try_from(outcome.elapsed().as_millis()).unwrap_or(u64::MAX),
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

/// The server `ripht serve` runs and `ripht doctor` probes: the application
/// directory with its own resolver and INI entries, served by the runtime
/// bundle's worker.
///
/// The worker must link exactly `extensions`, the set this binary entered its
/// engine process with, so a bundle whose worker is this binary is the one that
/// starts. The builder takes a clone of `bundle`; the caller keeps the original
/// and with it the generation's lease.
fn application_server(
    app: &Path,
    bundle: &PhpBuild,
    config: &RiphtConfig,
    resolver: ResolverConfig,
    pool: PoolConfig,
    extensions: &RegisteredExtensions,
) -> ServeBuilder {
    serve_directory(app, bundle.clone())
        .php_ini(config)
        .pool(pool)
        .extensions(extensions)
        .resolver(resolver)
        .router(HostRouterConfig::new(
            NonZeroUsize::new(REQUEST_BODY_LIMIT).expect("nonzero body limit"),
        ))
}

/// Refuses INI entries the worker could not hand the children its PHP forks,
/// for an application whose Composer autoload boots them.
fn check_fork_ini(
    app: &Path,
    server: &ServeBuilder,
    worker: Option<&Worker>,
    selected: &str,
) -> Result<(), Box<Problem>> {
    if crate::run::directory_fork_boot(app).is_none() {
        return Ok(());
    }
    match server.fork_ini_fits(worker.map(Worker::php)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(Problem::reported(
            "serve_php_ini_too_long",
            "The [php.ini] entries are too long: a PHP worker hands them to the processes it forks, and with its own settings they must fit in 2,048 bytes.",
        ))),
        Err(error) => Err(Box::new(serve_problem(&error, selected))),
    }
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

fn probe_application(
    app: &Path,
    bundle: &PhpBuild,
    worker: Option<&Worker>,
    app_config: &RiphtConfig,
    resolver_config: &ResolverConfig,
    extensions: &RegisteredExtensions,
    probe_path: &str,
) -> Result<ProbeOutcome, ProbeFailure> {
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
    let server = application_server(
        app,
        bundle,
        app_config,
        resolver_config.clone(),
        config,
        extensions,
    )
    .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
    check_fork_ini(app, &server, worker, bundle.metadata().php_version())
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
        .next(["ripht", "use"])
        .debug(error);
    }
    if let Some(source) = std::iter::successors(error.source(), |error| (*error).source())
        .find_map(|error| error.downcast_ref::<io::Error>())
    {
        let message = if source.kind() == io::ErrorKind::AddrInUse {
            "That address is already in use. Choose another port with --addr."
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
        return Problem::reported(
            "serve_worker_not_ready",
            format!(
                "A PHP worker ended before it was ready. If its PHP build was made by an earlier Ripht, replace it with `ripht use {branch}` or rebuild it with `ripht build`."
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
        ServeErrorKind::PhpBuild | ServeErrorKind::RuntimePathNotUtf8 => (
            "serve_worker_unavailable",
            "Ripht couldn't open the executable for the selected PHP build.",
        ),
        ServeErrorKind::MissingBindAddress => (
            "serve_address_invalid",
            "Supply a listening address with --addr.",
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
        problem.next(["ripht", "use"])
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

    if !report.php_success {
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

async fn cleanup_probe_server(control: &ServerControl) -> Result<ProbeCleanup, String> {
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

pub(crate) fn profile_message(profile: &RuntimeProfileMetadata) -> String {
    [
        format!(
            "PHP {} ({:?}, {:?})",
            profile.php_version(),
            profile.sapi(),
            profile.thread_model()
        ),
        format!("target: {}", profile.target().triple()),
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
            "ext.check",
            healthy,
            Some(ComposerData { composer: report }),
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
        NotFound => {
            "Ripht couldn't find Composer. Install Composer or supply it with --composer-bin."
        }
        PathInvalid => "Check the Composer executable or PHAR supplied with --composer-bin.",
        SpawnFailed => "Ripht couldn't start Composer.",
        ExitNonzero => "This PHP build did not pass the Composer requirements check.",
        Timeout => "Composer took too long to check the PHP requirements.",
        InvalidJson => "Composer returned an unreadable requirements report.",
    };
    let mut problem = Problem::reported(code.as_str(), message);
    if code == ExitNonzero {
        if let Some(app) = app.to_str() {
            problem = problem.next(["ripht", "ext", "check", "--app", app]);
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
