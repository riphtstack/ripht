use std::collections::BTreeSet;
use std::error::Error;
use std::io::{IsTerminal, Read};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request};
use clap::{Args, Parser, Subcommand, ValueEnum};
use command_group::{CommandGroup, GroupChild};
use http_body_util::BodyExt;
use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpExecutionReport, PhpRequestPayload,
    PhpResponseEvent, PoolConfig, ResolvedExtensions, ResolverConfig, RestartPolicy,
    RuntimeAdapter, RuntimeBundle, RuntimeError, RuntimeProfileMetadata, ServePlan, ServeResolver,
    WorkerCommand, WorkerCount, host_router, project_request, serve_router,
};
use semver::Version as SemverVersion;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tower::ServiceExt;
use tracing_subscriber::EnvFilter;

mod composer;

const DEFAULT_RUNTIME_STORE: &str = ".ripht/runtime/default";
const DEFAULT_ADDRESS: &str = "127.0.0.1:8080";
const DEFAULT_DOCUMENT_ROOT: &str = "public";
const DEFAULT_ENTRY_SCRIPT: &str = "index.php";
const DEFAULT_PROBE_PATH: &str = "/";
const CONSUMER_SPC_PROVIDER: &str = "consumer-spc";
const CONSUMER_BUILD_CAPABILITIES_SCHEMA: &str = "consumer.build_capabilities";
const CONSUMER_BUILD_CAPABILITIES_VERSION: u64 = 2;
const CONSUMER_BUILD_CAPABILITY_VERSION: u64 = 2;
const PROVIDER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROVIDER_PROBE_OUTPUT_LIMIT: usize = 64 * 1024;
const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_CLEANUP_WATCHDOG: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "ripht", version, about = "PHP-first application host")]
struct Cli {
    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Debug, Subcommand)]
enum CommandKind {
    /// Serve a PHP application.
    Serve(ServeArgs),
    /// Inspect or build a PHP runtime bundle.
    Runtime(Box<RuntimeArgs>),
    /// Inspect the extensions selected by a runtime bundle.
    Ext(ExtArgs),
    /// Validate the runtime bundle and application Composer platform.
    Doctor(DoctorArgs),
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Application root containing the configured document root and entry script.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Document root relative to the application root.
    #[arg(long, default_value = DEFAULT_DOCUMENT_ROOT, value_name = "DIR")]
    document_root: PathBuf,
    /// Front-controller script relative to the document root.
    #[arg(long, default_value = DEFAULT_ENTRY_SCRIPT, value_name = "FILE")]
    entry_script: PathBuf,
    /// Runtime store containing `current`.
    #[arg(long, default_value = DEFAULT_RUNTIME_STORE)]
    runtime_store: PathBuf,
    /// Listener address.
    #[arg(long, default_value = DEFAULT_ADDRESS)]
    addr: String,
    /// Number of PHP worker processes.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    workers: u32,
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
#[command(args_conflicts_with_subcommands = true)]
struct RuntimeArgs {
    #[command(subcommand)]
    command: Option<RuntimeCommand>,
    /// Runtime store containing `current`.
    #[arg(long, default_value = DEFAULT_RUNTIME_STORE)]
    runtime_store: PathBuf,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum RuntimeCommand {
    /// Delegate immutable runtime composition to the Consumer/SPC provider.
    Build(BuildArgs),
}

#[derive(Debug, Args)]
struct BuildArgs {
    /// Consumer executable that provides the `build` capability.
    #[arg(long = "consumer-bin", default_value = "consumer", value_name = "PATH")]
    consumer_bin: PathBuf,
    /// Consumer source checkout used to compose the PHP worker.
    #[arg(long, value_name = "DIR")]
    source: PathBuf,
    /// Ripht source checkout staged into the provider build.
    #[arg(long, value_name = "DIR")]
    ripht_source: PathBuf,
    /// Output directory receiving `<name>/current`.
    #[arg(long, default_value = ".ripht/runtime")]
    output: PathBuf,
    /// Runtime artifact name.
    #[arg(long, default_value = "default")]
    name: String,
    /// Build profile.
    #[arg(long, value_enum, default_value_t = BuildProfile::Release)]
    profile: BuildProfile,
    /// Additional static PHP extension.
    #[arg(long = "extension")]
    extensions: Vec<String>,
    /// Print the provider plan without building.
    #[arg(long)]
    plan: bool,
    /// Replace the selected current generation.
    #[arg(long)]
    force: bool,
    /// PHP executable override forwarded to Consumer.
    #[arg(long = "php-bin", value_name = "PATH")]
    php_bin: Option<PathBuf>,
    /// Composer executable override forwarded to Consumer.
    #[arg(long = "composer-bin", value_name = "PATH")]
    composer_bin: Option<PathBuf>,
    /// Cargo executable override forwarded to Consumer.
    #[arg(long = "cargo-bin", value_name = "PATH")]
    cargo_bin: Option<PathBuf>,
    /// Rust compiler executable override forwarded to Consumer.
    #[arg(long = "rustc-bin", value_name = "PATH")]
    rustc_bin: Option<PathBuf>,
    /// Static PHP CLI executable override forwarded to Consumer.
    #[arg(long = "spc-bin", value_name = "PATH")]
    spc_bin: Option<PathBuf>,
    /// Build target supported by the Consumer provider.
    #[arg(long, value_enum, default_value_t = BuildTarget::Host)]
    target: BuildTarget,
    /// Force a clean SPC source and buildroot.
    #[arg(long)]
    no_cache: bool,
    /// Permit dirty Consumer and Ripht source checkouts.
    #[arg(long = "allow-dirty")]
    allow_dirty: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BuildProfile {
    Release,
    Debug,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BuildTarget {
    Host,
}

#[derive(Debug, Args)]
struct ExtArgs {
    #[command(subcommand)]
    command: ExtCommand,
}

#[derive(Debug, Args)]
struct ExtListArgs {
    /// Runtime store containing `current`.
    #[arg(long, default_value = DEFAULT_RUNTIME_STORE)]
    runtime_store: PathBuf,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExtCheckArgs {
    /// Runtime store containing `current`.
    #[arg(long, default_value = DEFAULT_RUNTIME_STORE)]
    runtime_store: PathBuf,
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
    #[arg(long, default_value = DEFAULT_DOCUMENT_ROOT, value_name = "DIR")]
    document_root: PathBuf,
    /// Front-controller script relative to the document root.
    #[arg(long, default_value = DEFAULT_ENTRY_SCRIPT, value_name = "FILE")]
    entry_script: PathBuf,
    /// Origin-form path used for the application probe.
    #[arg(long, default_value = DEFAULT_PROBE_PATH, value_name = "PATH")]
    probe_path: String,
    /// Runtime store containing `current`.
    #[arg(long, default_value = DEFAULT_RUNTIME_STORE)]
    runtime_store: PathBuf,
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
struct RuntimeData<'a> {
    profile: &'a RuntimeProfileMetadata,
}

#[derive(Debug, Serialize)]
struct ExtensionListData<'a> {
    extensions: &'a ResolvedExtensions,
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
    Provider,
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

#[derive(Debug, Deserialize)]
struct ConsumerBuildCapabilities {
    schema: String,
    schema_version: u64,
    provider: String,
    capability: String,
    capability_version: u64,
    binary: ConsumerBinaryIdentity,
    options: Vec<ConsumerBuildOption>,
}

#[derive(Debug, Deserialize)]
struct ConsumerBinaryIdentity {
    version: String,
}

#[derive(Debug, Deserialize)]
struct ConsumerBuildOption {
    name: String,
    kind: String,
    arity: String,
    repeatable: bool,
    #[serde(default)]
    values: Vec<String>,
}

struct ProviderProbeOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stderr_truncated: bool,
}

struct ProviderProbeChild {
    child: GroupChild,
    armed: bool,
}

impl ProviderProbeChild {
    fn new(child: GroupChild) -> Self {
        Self { child, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProviderProbeChild {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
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

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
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

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    match cli.command {
        CommandKind::Serve(args) => {
            init_observability(args.log_format, args.log_level.as_deref())?;

            match run_serve(args) {
                Ok(()) => Ok(()),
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
        CommandKind::Runtime(args) => run_runtime(*args),
        CommandKind::Ext(args) => run_ext(args),
        CommandKind::Doctor(args) => run_doctor(args),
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

fn run_runtime(args: RuntimeArgs) -> Result<(), Box<dyn Error>> {
    if let Some(command) = args.command {
        return match command {
            RuntimeCommand::Build(build) => run_runtime_build(build),
        };
    }

    let bundle = RuntimeBundle::load_current(&args.runtime_store).map_err(|error| {
        command_error(
            args.json,
            "runtime",
            "runtime_load_failed",
            None,
            error.to_string(),
        )
    })?;
    if args.json {
        emit_json_response(
            "runtime",
            true,
            Some(RuntimeData {
                profile: bundle.metadata(),
            }),
            None,
        )?;
    } else {
        print_profile(bundle.metadata());
    }
    Ok(())
}

fn run_runtime_build(args: BuildArgs) -> Result<(), Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    let source = args
        .source
        .canonicalize()
        .map_err(|error| format!("Consumer source checkout is unavailable: {error}"))?;
    let ripht_source = args
        .ripht_source
        .canonicalize()
        .map_err(|error| format!("Ripht source checkout is unavailable: {error}"))?;
    let output = absolute_path(&cwd, &args.output);
    check_consumer_provider(&args.consumer_bin)?;

    let mut command = Command::new(&args.consumer_bin);
    command
        .args(["build", "--source"])
        .arg(source)
        .args(["--ripht-source"])
        .arg(ripht_source)
        .args(["--output"])
        .arg(&output)
        .args(["--name"])
        .arg(&args.name)
        .args(["--profile"])
        .arg(match args.profile {
            BuildProfile::Release => "release",
            BuildProfile::Debug => "debug",
        });
    command.args([
        "--target",
        match args.target {
            BuildTarget::Host => "host",
        },
    ]);
    for extension in args.extensions {
        command.arg("--extension").arg(extension);
    }
    for (flag, value) in [
        ("--php-bin", args.php_bin),
        ("--composer-bin", args.composer_bin),
        ("--cargo-bin", args.cargo_bin),
        ("--rustc-bin", args.rustc_bin),
        ("--spc-bin", args.spc_bin),
    ] {
        if let Some(value) = value {
            command.arg(flag).arg(value);
        }
    }
    if args.plan {
        command.arg("--plan");
    }
    if args.force {
        command.arg("--force");
    }
    if args.no_cache {
        command.arg("--no-cache");
    }
    if args.allow_dirty {
        command.arg("--allow-dirty");
    }
    let status = command.status()?;
    if !status.success() {
        return Err(format!("Consumer runtime build failed with {status}").into());
    }
    if !args.plan {
        let store = output.join(args.name);
        RuntimeBundle::load_current(&store).map_err(|error| {
            format!(
                "Consumer reported success but emitted an invalid runtime bundle at {}: {error}",
                store.display()
            )
        })?;
        println!("runtime bundle ready: {}", store.display());
    }
    Ok(())
}

fn absolute_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn check_consumer_provider(path: &Path) -> Result<(), Box<dyn Error>> {
    let capabilities = run_provider_probe(path, &["build", "--capabilities"])?;
    if !capabilities.status.success() {
        let detail = diagnostic(&capabilities.stderr, capabilities.stderr_truncated);
        return Err(format!(
            "Consumer provider `{}` does not advertise the runtime-build capability; install a compatible Consumer binary{}",
            path.display(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        )
        .into());
    }

    let capabilities: ConsumerBuildCapabilities =
        serde_json::from_slice(&capabilities.stdout).map_err(|error| {
            format!(
                "Consumer provider `{}` returned invalid build capabilities: {error}",
                path.display()
            )
        })?;
    if capabilities.schema != CONSUMER_BUILD_CAPABILITIES_SCHEMA
        || capabilities.schema_version != CONSUMER_BUILD_CAPABILITIES_VERSION
        || capabilities.provider != "consumer"
        || capabilities.capability != "runtime-build"
        || capabilities.capability_version != CONSUMER_BUILD_CAPABILITY_VERSION
        || SemverVersion::parse(capabilities.binary.version.trim()).is_err()
    {
        return Err(format!(
            "Consumer provider `{}` advertises an unsupported runtime-build capability",
            path.display()
        )
        .into());
    }
    validate_provider_options(path, &capabilities.options)?;
    Ok(())
}

fn validate_provider_options(
    path: &Path,
    options: &[ConsumerBuildOption],
) -> Result<(), Box<dyn Error>> {
    let mut names = BTreeSet::new();
    for option in options {
        if !names.insert(&option.name) {
            return Err(format!(
                "Consumer provider `{}` advertises duplicate build option `{}`",
                path.display(),
                option.name
            )
            .into());
        }
    }

    for (name, kind, arity, repeatable, values) in [
        ("--source", "path", "value", false, &[][..]),
        ("--ripht-source", "path", "value", false, &[][..]),
        ("--php-bin", "path", "value", false, &[][..]),
        ("--composer-bin", "path", "value", false, &[][..]),
        ("--cargo-bin", "path", "value", false, &[][..]),
        ("--rustc-bin", "path", "value", false, &[][..]),
        ("--spc-bin", "path", "value", false, &[][..]),
        ("--target", "enum", "value", false, &["host"][..]),
        (
            "--profile",
            "enum",
            "value",
            false,
            &["debug", "release"][..],
        ),
        ("--output", "path", "value", false, &[][..]),
        ("--name", "string", "value", false, &[][..]),
        ("--extension", "string", "value", true, &[][..]),
        ("--plan", "flag", "flag", false, &[][..]),
        ("--no-cache", "flag", "flag", false, &[][..]),
        ("--force", "flag", "flag", false, &[][..]),
        ("--allow-dirty", "flag", "flag", false, &[][..]),
    ] {
        let Some(option) = options.iter().find(|option| option.name == name) else {
            return Err(format!(
                "Consumer provider `{}` is missing required build option `{name}`",
                path.display()
            )
            .into());
        };
        if option.kind != kind
            || option.arity != arity
            || option.repeatable != repeatable
            || option.values != values
        {
            return Err(format!(
                "Consumer provider `{}` advertises incompatible semantics for `{name}`",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn run_provider_probe(path: &Path, args: &[&str]) -> Result<ProviderProbeOutput, Box<dyn Error>> {
    let mut command = Command::new(path);
    let child = command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .group_spawn()
        .map_err(|error| {
            format!(
                "unable to inspect Consumer provider `{}`: {error}",
                path.display()
            )
        })?;
    let mut child = ProviderProbeChild::new(child);
    let stdout = child
        .child
        .inner()
        .stdout
        .take()
        .ok_or("provider probe stdout was not captured")?;
    let stderr = child
        .child
        .inner()
        .stderr
        .take()
        .ok_or("provider probe stderr was not captured")?;
    let stdout_reader = thread::spawn(move || read_bounded(stdout));
    let stderr_reader = thread::spawn(move || read_bounded(stderr));
    let deadline = Instant::now() + PROVIDER_PROBE_TIMEOUT;
    let status = wait_for_provider(&mut child.child, deadline, path);
    let stdout = stdout_reader.join();
    let stderr = stderr_reader.join();
    let status = match status {
        Ok(status) => {
            child.disarm();
            status
        }
        Err(error) => return Err(error),
    };
    let (stdout, _) = stdout.map_err(|_| "provider stdout reader panicked")?;
    let (stderr, stderr_truncated) = stderr.map_err(|_| "provider stderr reader panicked")?;

    Ok(ProviderProbeOutput {
        status,
        stdout,
        stderr,
        stderr_truncated,
    })
}

fn wait_for_provider(
    child: &mut GroupChild,
    deadline: Instant,
    path: &Path,
) -> Result<ExitStatus, Box<dyn Error>> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                let cleanup_error = cleanup_provider(child);
                return Err(match cleanup_error {
                    Some(cleanup_error) => format!(
                        "Consumer provider `{}` capability probe failed: {error}; cleanup failed: {cleanup_error}",
                        path.display()
                    ),
                    None => format!(
                        "Consumer provider `{}` capability probe failed: {error}",
                        path.display()
                    ),
                }
                .into());
            }
        }
        if Instant::now() >= deadline {
            if let Some(error) = cleanup_provider(child) {
                return Err(format!(
                    "Consumer provider `{}` capability probe cleanup failed: {error}",
                    path.display()
                )
                .into());
            }
            return Err(format!(
                "Consumer provider `{}` capability probe timed out after {} seconds",
                path.display(),
                PROVIDER_PROBE_TIMEOUT.as_secs()
            )
            .into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn cleanup_provider(child: &mut GroupChild) -> Option<std::io::Error> {
    let kill_error = child.kill().err();
    let wait_error = child.wait().err();
    wait_error.or(kill_error)
}

fn read_bounded(mut reader: impl Read) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => {
                let remaining = PROVIDER_PROBE_OUTPUT_LIMIT.saturating_sub(output.len());
                if remaining == 0 {
                    truncated = true;
                } else {
                    output.extend_from_slice(&buffer[..length.min(remaining)]);
                    truncated |= length > remaining;
                }
            }
            Err(_) => break,
        }
    }
    (output, truncated)
}

fn diagnostic(bytes: &[u8], truncated: bool) -> String {
    let value = String::from_utf8_lossy(bytes);
    let value = value
        .lines()
        .map(redact_diagnostic_line)
        .collect::<Vec<_>>()
        .join(" ");
    let suffix = if truncated { " [truncated]" } else { "" };
    value
        .trim()
        .chars()
        .take(512usize.saturating_sub(suffix.len()))
        .chain(suffix.chars())
        .collect()
}

fn redact_diagnostic_line(line: &str) -> String {
    const SECRET_KEYS: &[&str] = &[
        "token",
        "access_token",
        "refresh_token",
        "password",
        "secret",
        "api_key",
        "authorization",
        "cookie",
    ];
    let mut output = line.to_string();
    for key in SECRET_KEYS {
        for separator in ["=", ":"] {
            let needle = format!("{key}{separator}");
            let lower = output.to_ascii_lowercase();
            if let Some(index) = lower.find(&needle) {
                let value_start = index + needle.len();
                output.replace_range(value_start.., "<redacted>");
            }
        }
    }
    output
}

fn run_ext(args: ExtArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        ExtCommand::List(args) => {
            let bundle = RuntimeBundle::load_current(&args.runtime_store).map_err(|error| {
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
                    println!("{} ({sources})", extension.name());
                }
            }
            Ok(())
        }
        ExtCommand::Check(args) => {
            let bundle = RuntimeBundle::load_current(&args.runtime_store).map_err(|error| {
                command_error(
                    args.json,
                    "ext.check",
                    "runtime_load_failed",
                    None,
                    error.to_string(),
                )
            })?;
            let app = args.app.canonicalize().map_err(|error| {
                command_error(
                    args.json,
                    "ext.check",
                    "application_unavailable",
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

fn run_doctor(args: DoctorArgs) -> Result<(), Box<dyn Error>> {
    let app = args
        .app
        .canonicalize()
        .map_err(|error| doctor_preflight_error(args.json, "application", error))?;
    let bundle = RuntimeBundle::load_current(args.runtime_store)
        .map_err(|error| doctor_preflight_error(args.json, "runtime", error))?;
    let composer = composer::check(&app, &bundle, args.composer_bin.as_deref(), args.dev);
    validate_probe_path(&args.probe_path)
        .map_err(|error| doctor_preflight_error(args.json, "probe_path", error))?;
    let resolver_config = application_resolver_config(&args.document_root, &args.entry_script)
        .map_err(|error| doctor_preflight_error(args.json, "resolver", error))?;
    let probe = ensure_consumer_provider(&bundle)
        .map_err(|error| ProbeFailure::new(ProbePhase::Provider, error.to_string()))
        .and_then(|()| {
            ServeResolver::new(&app, &resolver_config)
                .map_err(|error| ProbeFailure::new(ProbePhase::Resolver, error.to_string()))
        })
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
        },
        Err(error) => ApplicationProbeData {
            path: args.probe_path.as_str(),
            outcome: "failed",
            status: None,
            phase: Some(error.phase),
            observed_status: error.observed_status,
            report_status: error.report_status,
            error: Some(error.message.as_str()),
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

fn run_serve(args: ServeArgs) -> Result<(), Box<dyn Error>> {
    let app = args.app.canonicalize()?;
    let bundle = RuntimeBundle::load_current(&args.runtime_store)?;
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

    ensure_consumer_provider(&bundle)?;
    let resolver_config = application_resolver_config(&args.document_root, &args.entry_script)?;
    let resolver = ServeResolver::new(&app, &resolver_config)?;
    let command = bundle.worker_command(&app)?;
    let workers = NonZeroU32::new(args.workers).ok_or("workers must be nonzero")?;
    let config = host_pool_config(workers)?;
    let commands = vec![command; workers.get() as usize];
    run_async_serve(args.addr, app, resolver, commands, config)
}

fn ensure_consumer_provider(bundle: &RuntimeBundle) -> Result<(), Box<dyn Error>> {
    let provider = bundle.metadata().provenance().provider();
    if provider != CONSUMER_SPC_PROVIDER {
        return Err(format!(
            "this CLI serve path requires provider `{CONSUMER_SPC_PROVIDER}`, found `{provider}`"
        )
        .into());
    }
    Ok(())
}

fn run_async_serve(
    address: String,
    app: PathBuf,
    resolver: ServeResolver,
    commands: Vec<WorkerCommand>,
    config: PoolConfig,
) -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(&address).await?;
        let local_address = listener.local_addr()?;
        let worker_count = commands.len();
        let host = Arc::new(HostRuntime::start(config, commands, host_init(&app), resolver).await?);
        let router = host_router(
            Arc::clone(&host),
            || PhpAdapter,
            HostRouterConfig::new(
                NonZeroUsize::new(128 * 1024 * 1024).expect("nonzero body limit"),
            ),
        );
        tracing::info!(
            target: "ripht::server",
            event = "server.ready",
            address = %local_address,
            workers = worker_count,
            "ripht listening on {local_address}"
        );
        let graceful_shutdown = ripht_host::ShutdownRequest::graceful(
            Some("server signal".to_string()),
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(10)),
        )?;
        let shutdown_host = Arc::clone(&host);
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

            let _ = shutdown_host.request_shutdown(graceful_shutdown).await;
        };
        let serve_result = serve_router(listener, router, shutdown).await;
        if let Err(error) = serve_result {
            let cleanup = host
                .shutdown(ripht_host::ShutdownRequest::forced(Some(
                    "server failure".to_string(),
                )))
                .await;
            return match cleanup {
                Ok(_) => Err(error.into()),
                Err(cleanup) => Err(format!("{error}; host cleanup failed: {cleanup}").into()),
            };
        }

        host.wait_stopped().await?;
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
    let plan = resolver.resolve(&ripht_host::ServeRequest::get(probe_path));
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
                NonZeroUsize::new(128 * 1024 * 1024).expect("nonzero body limit"),
            ),
        );
        let operation = execute_probe_request(router, probe_path, completion_rx).await;

        let cleanup = cleanup_probe_host(&host).await;

        match (operation, cleanup) {
            (Ok(outcome), Ok(_)) => Ok(outcome),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(error)) => Err(ProbeFailure {
                phase: ProbePhase::Cleanup,
                message: format!("PHP worker cleanup failed: {error}"),
                observed_status: None,
                report_status: None,
            }),
            (Err(operation), Err(cleanup)) => Err(ProbeFailure {
                phase: operation.phase,
                message: format!("{operation}; PHP worker cleanup failed: {cleanup}"),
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
) -> Result<ProbeOutcome, ProbeFailure> {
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

    Ok(ProbeOutcome { http_status })
}

async fn cleanup_probe_host<P>(host: &Arc<HostRuntime<HostInit, P>>) -> Result<(), String>
where
    P: serde::Serialize + Send + Sync + 'static,
{
    let forced = ripht_host::ShutdownRequest::forced(Some("runtime doctor probe".to_string()));
    match tokio::time::timeout(PROBE_CLEANUP_WATCHDOG, host.shutdown(forced)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            let _ = host
                .request_shutdown(ripht_host::ShutdownRequest::forced(Some(
                    "runtime doctor probe watchdog".to_string(),
                )))
                .await;
            match tokio::time::timeout(PROBE_CLEANUP_WATCHDOG, host.wait_stopped()).await {
                Ok(Ok(_)) => Err(format!(
                    "exact PHP worker cleanup exceeded the {}s watchdog",
                    PROBE_CLEANUP_WATCHDOG.as_secs()
                )),
                Ok(Err(error)) => Err(format!(
                    "exact PHP worker cleanup exceeded the {}s watchdog and failed: {error}",
                    PROBE_CLEANUP_WATCHDOG.as_secs()
                )),
                Err(_) => Err(format!(
                    "exact PHP worker cleanup exceeded the {}s watchdog and did not finish",
                    PROBE_CLEANUP_WATCHDOG.as_secs()
                )),
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ProbeOutcome {
    http_status: u16,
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
        format!(
            "target: {}/{}",
            profile.target().os(),
            profile.target().arch()
        ),
        format!("provider: {}", profile.provenance().provider()),
        format!("fingerprint: {}", profile.runtime_fingerprint()),
        format!(
            "extensions: {}",
            profile
                .extensions()
                .iter()
                .map(|entry| entry.name())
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
    use std::io::Cursor;

    #[test]
    fn bounded_probe_output_keeps_the_limit_and_marks_truncation() {
        let input = vec![b'x'; PROVIDER_PROBE_OUTPUT_LIMIT + 1];

        let (output, truncated) = read_bounded(Cursor::new(input));

        assert_eq!(output.len(), PROVIDER_PROBE_OUTPUT_LIMIT);
        assert!(truncated);
    }

    #[test]
    fn provider_diagnostics_redact_secret_assignments() {
        let diagnostic = diagnostic(b"access_token=secret-value detail", false);

        assert!(!diagnostic.contains("secret-value"));
        assert!(diagnostic.contains("<redacted>"));
    }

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
    fn log_level_rejects_invalid_filter_directives() {
        assert!(parse_log_filter("ripht::access=info").is_ok());
        assert!(parse_log_filter("ripht::access=not-a-level").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn provider_timeout_reaps_the_owned_child() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 60"])
            .group_spawn()
            .unwrap();

        let result = wait_for_provider(&mut child, Instant::now(), Path::new("provider"));

        assert!(result.is_err());
        assert!(child.try_wait().unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn provider_timeout_reaps_descendants_and_joins_readers() {
        let started = Instant::now();

        let result = run_provider_probe(Path::new("sh"), &["-c", "sleep 60 & wait"]);

        assert!(result.is_err());
        assert!(started.elapsed() < PROVIDER_PROBE_TIMEOUT + Duration::from_secs(5));
    }
}
