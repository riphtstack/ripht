//! The installed Ripht command-line application.

use std::error::Error;
use std::io::IsTerminal;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request};
use clap::{Args, Parser, Subcommand, ValueEnum};
use http_body_util::BodyExt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ripht::advanced::extension::{EngineProcess, exit_by_signal};
use ripht::advanced::runtime::{RuntimeBundle, RuntimeError, WorkerCommand};
use ripht::advanced::serve::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpExecutionReport, PhpRequestPayload,
    PhpResponseEvent, PoolConfig, ResolverConfig, RestartPolicy, RuntimeAdapter, ServePlan,
    ServeRequest, ServeResolver, ServerBuilder, ShutdownOutcome, ShutdownRequest, TraceSelection,
    WorkerCount, host_router, project_request,
};
use ripht::config::{ConfigBuilder, ConfigOverrides, RiphtConfig};
use ripht::runtime::{BuiltExtensions, RuntimeProfileMetadata};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tower::ServiceExt;
use tracing_subscriber::EnvFilter;

mod composer;
#[cfg(all(feature = "console", any(target_os = "linux", target_os = "macos")))]
mod console;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod engine;
mod run;
mod runtime;

const DEFAULT_PROBE_PATH: &str = "/";
/// Largest request body this binary accepts.
///
/// Distinct from the response ceiling despite sharing a value: this bounds
/// what a client may upload, and the response limit bounds what PHP may
/// return. Naming it keeps a change to one from silently tracking the other.
const REQUEST_BODY_LIMIT: usize = 128 * 1024 * 1024;
const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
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

#[derive(Debug, Parser)]
#[command(name = "ripht", version, about = "PHP-first application host")]
struct Cli {
    /// Configuration file; otherwise discover ripht.toml for this command.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Debug, Subcommand)]
enum CommandKind {
    /// Run PHP code or a PHP script.
    Run(run::RunArgs),
    /// Serve a PHP application.
    Serve(ServeArgs),
    /// Manage the installed PHP runtimes.
    Runtime(Box<runtime::RuntimeArgs>),
    /// Inspect the extensions selected by a runtime bundle.
    Ext(ExtArgs),
    /// Validate the runtime bundle and application Composer platform.
    Doctor(DoctorArgs),
}

#[derive(Debug, Args)]
#[command(
    after_help = "Trace precedence: any --trace flags replace the resolved lower-precedence include list, and any --trace-exclude flags replace the resolved lower-precedence exclude list. Omitting either flag preserves that list. Use include = [] or exclude = [] in ripht.toml, [] in RIPHT_SERVE_TRACE_INCLUDE or RIPHT_SERVE_TRACE_EXCLUDE, or an empty builder list to clear one list."
)]
struct ServeArgs {
    /// Application root containing the configured document root and entry script.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Document root relative to the application root.
    #[arg(long, value_name = "DIR")]
    document_root: Option<PathBuf>,
    /// Front-controller script relative to the document root.
    #[arg(long, value_name = "FILE")]
    entry_script: Option<PathBuf>,
    /// Runtime store containing `current`.
    #[arg(long)]
    runtime_store: Option<PathBuf>,
    /// Listener address.
    #[arg(long)]
    addr: Option<String>,
    /// Number of PHP worker processes.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    workers: Option<u32>,
    /// Function pattern to include in request traces; repeat for more patterns.
    #[arg(long = "trace", value_name = "PATTERN")]
    trace: Vec<String>,
    /// Function pattern to exclude from request traces; repeat for more patterns.
    #[arg(long = "trace-exclude", value_name = "PATTERN")]
    trace_exclude: Vec<String>,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer-bin", value_name = "PATH")]
    composer_bin: Option<PathBuf>,
    /// Log output format; auto uses compact output on a TTY and JSON otherwise.
    #[arg(long, value_enum, default_value_t = LogFormat::Auto)]
    log_format: LogFormat,
    /// Tracing filter directive, overriding `RUST_LOG` when provided.
    #[arg(long, value_name = "DIRECTIVE")]
    log_level: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LogFormat {
    Auto,
    Compact,
    Json,
}

#[derive(Debug, Args)]
struct ExtArgs {
    #[command(subcommand)]
    command: ExtCommand,
}

#[derive(Debug, Args)]
struct ExtListArgs {
    /// Runtime store containing `current`.
    #[arg(long)]
    runtime_store: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExtCheckArgs {
    /// Runtime store containing `current`.
    #[arg(long)]
    runtime_store: Option<PathBuf>,
    /// Application root containing `composer.json`.
    #[arg(long, default_value = ".")]
    app: PathBuf,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer-bin", value_name = "PATH")]
    composer_bin: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ExtCommand {
    /// List extensions recorded in the runtime profile.
    List(ExtListArgs),
    /// Check the selected runtime against the application's Composer lock file.
    Check(ExtCheckArgs),
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Application root containing `composer.json`.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Document root relative to the application root.
    #[arg(long, value_name = "DIR")]
    document_root: Option<PathBuf>,
    /// Front-controller script relative to the document root.
    #[arg(long, value_name = "FILE")]
    entry_script: Option<PathBuf>,
    /// Origin-form path used for the application probe.
    #[arg(long, default_value = DEFAULT_PROBE_PATH, value_name = "PATH")]
    probe_path: String,
    /// Runtime store containing `current`.
    #[arg(long)]
    runtime_store: Option<PathBuf>,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer-bin", value_name = "PATH")]
    composer_bin: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

const CLI_SCHEMA: &str = "ripht.cli";
const CLI_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
struct CliResponse<T> {
    schema: &'static str,
    schema_version: u32,
    command: &'static str,
    ok: bool,
    data: Option<T>,
    error: Option<CliResponseError>,
}

#[derive(Debug, Serialize)]
struct CliResponseError {
    code: &'static str,
    message: String,
    phase: Option<&'static str>,
}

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
struct JsonAlreadyRendered;

impl std::fmt::Display for JsonAlreadyRendered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON output was already rendered")
    }
}

impl Error for JsonAlreadyRendered {}

#[derive(Debug)]
struct ServeErrorRendered;

impl std::fmt::Display for ServeErrorRendered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("serve error was emitted through the configured logger")
    }
}

impl Error for ServeErrorRendered {}

#[derive(Debug)]
struct ServeFailure {
    reason_code: &'static str,
    message: String,
}

impl std::fmt::Display for ServeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ServeFailure {}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HostInit {
    application: String,
    app_env: String,
    serve_identity: ServeIdentity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ServeIdentity {
    instance_id: String,
    generation: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProbePhase {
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
}

#[derive(Clone, Debug)]
struct ProbeCompletion {
    head_status: Option<u16>,
    report: PhpExecutionReport,
}

struct ProbeAdapter {
    completion: Arc<Mutex<Option<oneshot::Sender<ProbeCompletion>>>>,
    head_status: Option<u16>,
}

impl ProbeAdapter {
    fn new(completion: Arc<Mutex<Option<oneshot::Sender<ProbeCompletion>>>>) -> Self {
        Self {
            completion,
            head_status: None,
        }
    }
}

impl RuntimeAdapter<DynamicRequest> for ProbeAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        match event {
            PhpResponseEvent::Head { status, .. } => self.head_status = Some(*status),
            PhpResponseEvent::RequestDone { report, .. } => {
                let completion = ProbeCompletion {
                    head_status: self.head_status,
                    report: report.clone(),
                };
                if let Ok(mut sender) = self.completion.lock()
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(completion);
                }
            }
            // The doctor probe checks that a request completes, not what it
            // spent its time on.
            PhpResponseEvent::Trace { .. }
            | PhpResponseEvent::Body { .. }
            | PhpResponseEvent::Flush
            | PhpResponseEvent::ResponseEnd { .. }
            | PhpResponseEvent::ResponseAbort { .. } => {}
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}
struct PhpAdapter;

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, _frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

/// Enters the engine process before anything else: a process spawned by
/// `ripht_process_run` is this binary, and it boots as a fork child from inside
/// `EngineProcess::enter` without reaching argument parsing. `process` drops at
/// the end of `main`, closing every floor handle PHP left open and joining the
/// duplex handlers before the exit code is returned. A run ended by SIGINT or
/// SIGTERM exits by that signal after the drop.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> ExitCode {
    let process = match engine::engine_extensions()
        .map_err(Box::<dyn Error>::from)
        .and_then(|registered| EngineProcess::enter(registered).map_err(Box::from))
    {
        Ok(process) => process,
        Err(error) => {
            eprintln!("error: {error}");

            return ExitCode::from(1);
        }
    };

    let outcome = run(Cli::parse(), &process);

    if let Err(error) = &outcome
        && let Some(run::SignalExit(signal)) = error.downcast_ref::<run::SignalExit>()
    {
        let signal = *signal;

        drop(process);
        exit_by_signal(signal);
    }

    let code = exit_code(outcome);

    drop(process);

    code
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    exit_code(run(Cli::parse()))
}

fn exit_code(outcome: Result<ExitCode, Box<dyn Error>>) -> ExitCode {
    match outcome {
        Ok(code) => code,
        Err(error) => {
            if error.downcast_ref::<JsonAlreadyRendered>().is_none()
                && error.downcast_ref::<ServeErrorRendered>().is_none()
            {
                eprintln!("error: {error}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(
    cli: Cli,
    #[cfg(any(target_os = "linux", target_os = "macos"))] process: &EngineProcess,
) -> Result<ExitCode, Box<dyn Error>> {
    let config_file = cli.config;
    match cli.command {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        CommandKind::Run(args) => run::execute(args, config_file.as_deref(), process),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        CommandKind::Run(args) => run::execute(args, config_file.as_deref()),
        CommandKind::Serve(args) => {
            init_observability(args.log_format, args.log_level.as_deref())?;

            match run_serve(args, config_file.as_deref()) {
                Ok(()) => Ok(ExitCode::SUCCESS),
                Err(error) => {
                    let error_text = error.to_string().replace(['\r', '\n'], " | ");
                    if let Some(failure) = error.downcast_ref::<ServeFailure>() {
                        tracing::error!(
                            target: "ripht::server",
                            event = "server.error",
                            error_code = "serve_failed",
                            reason_code = failure.reason_code,
                            error = %error_text,
                            "ripht serve failed"
                        );
                    } else {
                        tracing::error!(
                            target: "ripht::server",
                            event = "server.error",
                            error_code = "serve_failed",
                            error = %error_text,
                            "ripht serve failed"
                        );
                    }
                    Err(Box::new(ServeErrorRendered))
                }
            }
        }
        CommandKind::Runtime(args) => {
            runtime::execute(*args, config_file.as_deref()).map(|()| ExitCode::SUCCESS)
        }
        CommandKind::Ext(args) => run_ext(args, config_file.as_deref()).map(|()| ExitCode::SUCCESS),
        CommandKind::Doctor(args) => {
            run_doctor(args, config_file.as_deref()).map(|()| ExitCode::SUCCESS)
        }
    }
}

fn resolve_config(
    app_root: &Path,
    config_file: Option<&Path>,
    overrides: ConfigOverrides,
) -> Result<RiphtConfig, Box<dyn Error>> {
    let invocation_dir = std::env::current_dir()?;
    Ok(ConfigBuilder::new(app_root, invocation_dir)
        .config_file(config_file.map(Path::to_path_buf))
        .environment(std::env::vars_os())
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

fn run_ext(args: ExtArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    match args.command {
        ExtCommand::List(args) => {
            let config = resolve_config(
                &std::env::current_dir()?,
                config_file,
                ConfigOverrides {
                    runtime_store: args.runtime_store,
                    ..ConfigOverrides::default()
                },
            )
            .map_err(|error| {
                command_error(
                    args.json,
                    "ext.list",
                    "config_invalid",
                    Some("config"),
                    error.to_string(),
                )
            })?;
            let bundle =
                RuntimeBundle::load_current(config.runtime_store_path()).map_err(|error| {
                    command_error(
                        args.json,
                        "ext.list",
                        "runtime_load_failed",
                        None,
                        error.to_string(),
                    )
                })?;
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
                    println!(
                        "{} ({sources}) {}{version}",
                        extension.name(),
                        extension.origin()
                    );
                }
            }
            Ok(())
        }
        ExtCommand::Check(args) => {
            let app = args.app.canonicalize().map_err(|error| {
                command_error(
                    args.json,
                    "ext.check",
                    "application_unavailable",
                    None,
                    error.to_string(),
                )
            })?;
            let config = resolve_config(
                &app,
                config_file,
                ConfigOverrides {
                    runtime_store: args.runtime_store,
                    ..ConfigOverrides::default()
                },
            )
            .map_err(|error| {
                command_error(
                    args.json,
                    "ext.check",
                    "config_invalid",
                    Some("config"),
                    error.to_string(),
                )
            })?;
            let bundle =
                RuntimeBundle::load_current(config.runtime_store_path()).map_err(|error| {
                    command_error(
                        args.json,
                        "ext.check",
                        "runtime_load_failed",
                        None,
                        error.to_string(),
                    )
                })?;
            let report = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
            render_composer_check(&report, args.json)
        }
    }
}

fn application_resolver_config(
    document_root: &Path,
    entry_script: &Path,
) -> Result<ResolverConfig, Box<dyn Error>> {
    validate_relative_cli_path(document_root, "--document-root")?;
    validate_relative_cli_path(entry_script, "--entry-script")?;

    Ok(ResolverConfig {
        public_root: document_root.to_path_buf(),
        entry: document_root.join(entry_script),
        index: vec![slash_path(entry_script), "index.html".to_string()],
        try_files: vec![
            "{path}".to_string(),
            "{path}/".to_string(),
            "{entry}".to_string(),
        ],
        ..ResolverConfig::default()
    })
}

fn validate_relative_cli_path(path: &Path, flag: &str) -> Result<(), Box<dyn Error>> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(format!("{flag} must be a non-empty path relative to APP").into());
    }

    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::Prefix(_)
        )
    }) {
        return Err(format!("{flag} must not escape APP").into());
    }

    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn validate_probe_path(path: &str) -> Result<(), Box<dyn Error>> {
    if !path.starts_with('/') || path.contains(['?', '\\']) {
        return Err("--probe-path must be an origin-form path without a query".into());
    }
    Ok(())
}

fn run_doctor(args: DoctorArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let app = args
        .app
        .canonicalize()
        .map_err(|error| doctor_preflight_error(args.json, "application", error))?;
    let config = resolve_config(
        &app,
        config_file,
        ConfigOverrides {
            public: args.document_root,
            entry_script: args.entry_script,
            runtime_store: args.runtime_store,
            ..ConfigOverrides::default()
        },
    )
    .map_err(|error| doctor_preflight_error(args.json, "config", error))?;
    let bundle = RuntimeBundle::load_current(config.runtime_store_path())
        .map_err(|error| doctor_preflight_error(args.json, "runtime", error))?;
    let composer = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
    validate_probe_path(&args.probe_path)
        .map_err(|error| doctor_preflight_error(args.json, "probe_path", error))?;
    let resolver_config = application_resolver_config(config.public(), config.entry_script())
        .map_err(|error| doctor_preflight_error(args.json, "resolver", error))?;
    let probe = ServeResolver::new(&app, &resolver_config)
        .map_err(|error| ProbeFailure::new(ProbePhase::Resolver, error.to_string()))
        .and_then(|resolver| probe_application(&app, &bundle, resolver, args.probe_path.as_str()));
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
    let healthy = composer.is_satisfied() && probe.is_ok();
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
        runtime: bundle.metadata(),
        composer: &composer,
        worker_startup,
        worker_error,
        application_probe,
    };
    if args.json {
        let error = (!healthy).then(|| CliResponseError {
            code: "doctor_failed",
            message: "runtime doctor found unsatisfied requirements".to_string(),
            phase: None,
        });
        emit_json_response("doctor", healthy, Some(data), error)?;
        if !healthy {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if healthy {
        println!(
            "ok: runtime bundle, Composer platform, worker startup, and application probe are satisfied"
        );
        if let Ok(ProbeOutcome {
            cleanup: cleanup @ ProbeCleanup::Delayed(_),
            ..
        }) = probe
        {
            println!("warning: {}", cleanup_delay_notice(cleanup));
        }
        print_profile(bundle.metadata());
    } else {
        let mut details = Vec::new();
        if !composer.is_satisfied() {
            details.push(composer_failure_message(&composer));
        }
        if let Some(error) = worker_error {
            details.push(format!("PHP worker unavailable: {error}"));
        }
        if let Some(error) = application_probe_error {
            details.push(format!("application probe failed: {error}"));
        }
        details.push(profile_message(bundle.metadata()));
        details.push("runtime doctor found unsatisfied requirements".to_string());
        return Err(details.join("\n").into());
    }
    Ok(())
}

fn doctor_preflight_error(
    json: bool,
    phase: &'static str,
    error: impl std::fmt::Display,
) -> Box<dyn Error> {
    if json {
        return match emit_json_response(
            "doctor",
            false,
            None::<()>,
            Some(CliResponseError {
                code: "preflight_failed",
                message: error.to_string(),
                phase: Some(phase),
            }),
        ) {
            Ok(()) => Box::new(JsonAlreadyRendered),
            Err(render_error) => render_error,
        };
    }
    format!("runtime doctor {phase} preflight failed: {error}").into()
}

fn run_serve(args: ServeArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let app = args.app.canonicalize()?;
    let trace_include = (!args.trace.is_empty()).then_some(args.trace);
    let trace_exclude = (!args.trace_exclude.is_empty()).then_some(args.trace_exclude);
    let config = resolve_config(
        &app,
        config_file,
        ConfigOverrides {
            public: args.document_root,
            entry_script: args.entry_script,
            runtime_store: args.runtime_store,
            address: args.addr,
            workers: args.workers,
            trace_include,
            trace_exclude,
            ..ConfigOverrides::default()
        },
    )?;
    // The bundle holds the generation's lease, so it must stay in scope until
    // the server has stopped.
    let bundle = RuntimeBundle::load_current(config.runtime_store_path())?;
    let composer = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
    if !composer.is_satisfied() {
        return Err(Box::new(ServeFailure {
            reason_code: composer.failure_code.map_or(
                "composer_spawn_failed",
                composer::ComposerFailureCode::as_str,
            ),
            message: format!(
                "{}\nComposer platform check failed before serve startup",
                composer_serve_failure_message(&composer)
            ),
        }));
    }

    let resolver_config = application_resolver_config(config.public(), config.entry_script())?;
    let resolver = ServeResolver::new(&app, &resolver_config)?;
    let trace_selection =
        if config.trace_includes().is_empty() && config.trace_excludes().is_empty() {
            None
        } else {
            Some(TraceSelection::new(
                config.trace_includes().to_vec(),
                config.trace_excludes().to_vec(),
            ))
        };
    let command = bundle
        .worker_command(&app)?
        .function_tracing(trace_selection.is_some());
    let workers = config.workers();
    let pool_config = host_pool_config(workers)?;
    let commands = vec![command; workers.get() as usize];
    run_async_serve(
        config.address().to_owned(),
        app,
        resolver,
        commands,
        pool_config,
        trace_selection,
    )
}

fn run_async_serve(
    address: String,
    app: PathBuf,
    resolver: ServeResolver,
    commands: Vec<WorkerCommand>,
    config: PoolConfig,
    trace_selection: Option<TraceSelection>,
) -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let address = address.parse()?;
        let worker_count = commands.len();
        let mut server = ServerBuilder::new(
            address,
            config,
            commands,
            host_init(&app),
            resolver,
            || PhpAdapter,
            HostRouterConfig::new(
                NonZeroUsize::new(REQUEST_BODY_LIMIT).expect("nonzero body limit"),
            ),
        );
        if let Some(selection) = trace_selection {
            server = server.trace_selection(selection);
        }
        let server = server.start().await?;
        let local_address = server.local_address();
        let control = server.control();
        tracing::info!(
            target: "ripht::server",
            event = "server.ready",
            address = %local_address,
            workers = worker_count,
            "ripht listening on {local_address}"
        );
        let graceful_shutdown = ShutdownRequest::graceful(
            Some("server signal".to_string()),
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(10)),
        )?;
        let shutdown = async move {
            #[cfg(unix)]
            {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = terminate.recv() => {},
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
        };
        let completion = server.wait();
        tokio::pin!(completion);

        tokio::select! {
            result = &mut completion => {
                result?;
            }
            () = shutdown => {
                control.request_shutdown(graceful_shutdown).await?;
                completion.await?;
            }
        }
        Ok::<_, Box<dyn Error>>(())
    })
}

fn host_pool_config(workers: NonZeroU32) -> Result<PoolConfig, Box<dyn Error>> {
    Ok(PoolConfig::builder(WorkerCount::Fixed(workers))
        .queue(NonZeroU32::new(128).expect("nonzero queue"))
        .max_requests(NonZeroU32::new(1_000_000).expect("nonzero request limit"))
        .request_timeout(Duration::from_secs(30))
        .startup_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_secs(5))
        .restart(RestartPolicy::OnCrash)
        .build()?)
}

fn host_init(app: &Path) -> HostInit {
    HostInit {
        application: app.display().to_string(),
        app_env: "dev".to_string(),
        serve_identity: ServeIdentity {
            instance_id: format!("{:032x}", std::process::id()),
            generation: 1,
        },
    }
}

fn probe_application(
    app: &Path,
    bundle: &RuntimeBundle,
    resolver: ServeResolver,
    probe_path: &str,
) -> Result<ProbeOutcome, ProbeFailure> {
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

    let command = bundle.worker_command(app).map_err(|error| {
        ProbeFailure::new(
            ProbePhase::WorkerCommand,
            format!("PHP worker command is unavailable: {error}"),
        )
    })?;
    let workers = NonZeroU32::MIN;
    let config = host_pool_config(workers)
        .map_err(|error| ProbeFailure::new(ProbePhase::WorkerCommand, error.to_string()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::WorkerCommand,
                format!("unable to create the application probe runtime: {error}"),
            )
        })?;
    runtime.block_on(async move {
        let host = Arc::new(
            HostRuntime::start(config, vec![command], host_init(app), resolver)
                .await
                .map_err(|error| {
                    ProbeFailure::new(
                        ProbePhase::WorkerStartup,
                        format!("PHP worker startup failed: {error}"),
                    )
                })?,
        );

        let (completion_tx, completion_rx) = oneshot::channel();
        let completion = Arc::new(Mutex::new(Some(completion_tx)));
        let router = host_router(
            Arc::clone(&host),
            {
                let completion = Arc::clone(&completion);
                move || ProbeAdapter::new(Arc::clone(&completion))
            },
            HostRouterConfig::new(
                NonZeroUsize::new(REQUEST_BODY_LIMIT).expect("nonzero body limit"),
            ),
        );
        let operation = execute_probe_request(router, probe_path, completion_rx).await;

        // Descendant teardown is deliberately not attempted here. The host's
        // worker lifecycle reads each worker's process tree while the worker is
        // alive and kills what survives it, so the scratch host below inherits
        // that for free. Repeating it here would be a second, divergent
        // forced-stop path in this binary, and it would have to be wrong: a
        // capture needs a live root, and by the time this cleanup runs the
        // worker is already dying.
        let cleanup = cleanup_probe_host(&host).await;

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

async fn execute_probe_request(
    router: axum::Router,
    probe_path: &str,
    completion_rx: oneshot::Receiver<ProbeCompletion>,
) -> Result<u16, ProbeFailure> {
    let request = Request::builder()
        .method(Method::GET)
        .uri(probe_path)
        .body(Body::empty())
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::Request,
                format!("application probe request is invalid: {error}"),
            )
        })?;
    let response = tokio::time::timeout(APPLICATION_PROBE_TIMEOUT, router.oneshot(request))
        .await
        .map_err(|_| {
            ProbeFailure::new(
                ProbePhase::Request,
                "application probe timed out before the HTTP response completed",
            )
        })?
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::Request,
                format!("application probe router failed: {error:?}"),
            )
        })?;
    let http_status = response.status().as_u16();
    response.into_body().collect().await.map_err(|error| {
        ProbeFailure::new(
            ProbePhase::Response,
            format!("application probe body failed: {error}"),
        )
    })?;

    let completion = tokio::time::timeout(APPLICATION_PROBE_TIMEOUT, completion_rx)
        .await
        .map_err(|_| {
            ProbeFailure::new(
                ProbePhase::Response,
                "PHP request completion did not arrive before the deadline",
            )
        })?
        .map_err(|_| {
            ProbeFailure::new(
                ProbePhase::Response,
                "PHP worker ended before reporting request completion",
            )
        })?;

    if !completion.report.php_success {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP execution did not complete successfully",
        ));
    }
    if completion.report.aborted || completion.report.timed_out {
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
        .with_statuses(Some(http_status), Some(completion.report.status_code)));
    }
    if completion.head_status != Some(http_status) || completion.report.status_code != http_status {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            format!(
                "application probe status mismatch: HTTP {http_status}, head {:?}, report {}",
                completion.head_status, completion.report.status_code
            ),
        )
        .with_statuses(
            completion.head_status.or(Some(http_status)),
            Some(completion.report.status_code),
        ));
    }

    Ok(http_status)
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

async fn cleanup_probe_host<P>(host: &Arc<HostRuntime<HostInit, P>>) -> Result<ProbeCleanup, String>
where
    P: serde::Serialize + Send + Sync + 'static,
{
    let started = tokio::time::Instant::now();
    let forced = ShutdownRequest::forced(Some("runtime doctor probe".to_string()));

    match cleanup_window(PROBE_CLEANUP_WATCHDOG, host.shutdown(forced)).await {
        CleanupWindow::Retired => return Ok(ProbeCleanup::Prompt(started.elapsed())),
        CleanupWindow::Failed(error) => return Err(cleanup_failed(started.elapsed(), &error)),
        CleanupWindow::Expired => {}
    }

    let _ = host
        .request_shutdown(ShutdownRequest::forced(Some(
            "runtime doctor probe watchdog".to_string(),
        )))
        .await;
    let escalated = cleanup_window(PROBE_CLEANUP_WATCHDOG, host.wait_stopped()).await;

    escalated_cleanup_verdict(escalated, started.elapsed())
}

async fn cleanup_window(
    window: Duration,
    shutdown: impl Future<Output = Result<ShutdownOutcome, RuntimeError>>,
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

fn print_profile(profile: &RuntimeProfileMetadata) {
    println!("{}", profile_message(profile));
}

fn profile_message(profile: &RuntimeProfileMetadata) -> String {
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

fn emit_json_response<T: Serialize>(
    command: &'static str,
    ok: bool,
    data: Option<T>,
    error: Option<CliResponseError>,
) -> Result<(), Box<dyn Error>> {
    let response = CliResponse {
        schema: CLI_SCHEMA,
        schema_version: CLI_SCHEMA_VERSION,
        command,
        ok,
        data,
        error,
    };
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

fn command_error(
    json: bool,
    command: &'static str,
    code: &'static str,
    phase: Option<&'static str>,
    message: String,
) -> Box<dyn Error> {
    if !json {
        return message.into();
    }

    match emit_json_response(
        command,
        false,
        None::<()>,
        Some(CliResponseError {
            code,
            message,
            phase,
        }),
    ) {
        Ok(()) => Box::new(JsonAlreadyRendered),
        Err(error) => error,
    }
}

fn render_composer_check(
    report: &composer::ComposerReport,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    if json {
        let error = (!report.is_satisfied()).then(|| CliResponseError {
            code: "composer_unsatisfied",
            message: "Composer platform check is not satisfied".to_string(),
            phase: None,
        });
        emit_json_response(
            "ext.check",
            report.is_satisfied(),
            Some(ComposerData { composer: report }),
            error,
        )?;
        if !report.is_satisfied() {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if report.is_satisfied() {
        println!("ok: Composer platform check {}", report.summary());
    } else {
        return Err(composer_failure_message(report).into());
    }

    Ok(())
}

fn composer_failure_message(report: &composer::ComposerReport) -> String {
    let mut lines = vec![format!("Composer platform check {}", report.summary())];

    if let Some(error) = &report.error {
        lines.push(format!("detail: {error}"));
    }

    lines.join("\n")
}

fn composer_serve_failure_message(report: &composer::ComposerReport) -> String {
    let lock = match report.lock {
        composer::ComposerLockStatus::Used => "used",
        composer::ComposerLockStatus::Missing => "missing",
        composer::ComposerLockStatus::NotApplicable => "not_applicable",
    };
    let exit_code = report
        .exit_code
        .map_or_else(|| "none".to_string(), |code| code.to_string());
    let reason_code = report.failure_code.map_or(
        "composer_spawn_failed",
        composer::ComposerFailureCode::as_str,
    );

    format!(
        "Composer platform check {} (reason_code={reason_code}, lock={lock}, exit_code={exit_code}, timed_out={}, stdout_truncated={}, stderr_truncated={})",
        report.summary(),
        report.timed_out,
        report.stdout_truncated,
        report.stderr_truncated,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_flags_are_local_to_their_leaf_commands() {
        let parsed = Cli::try_parse_from(["ripht", "ext", "check", "--json"]).unwrap();
        assert!(matches!(
            parsed.command,
            CommandKind::Ext(ExtArgs {
                command: ExtCommand::Check(ExtCheckArgs { json: true, .. })
            })
        ));

        assert!(Cli::try_parse_from(["ripht", "ext", "--json", "check"]).is_err());
        assert!(
            Cli::try_parse_from([
                "ripht",
                "runtime",
                "build",
                "--json",
                "--source",
                ".",
                "--ripht-source",
                "."
            ])
            .is_err()
        );

        for args in [
            vec!["ripht", "runtime", "--json", "build"],
            vec!["ripht", "runtime", "--runtime-store", "store", "build"],
            vec!["ripht", "runtime", "build", "--json"],
            vec!["ripht", "runtime", "build", "--runtime-store", "store"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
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
    fn log_level_rejects_invalid_filter_directives() {
        assert!(parse_log_filter("ripht::access=info").is_ok());
        assert!(parse_log_filter("ripht::access=not-a-level").is_err());
    }
}
