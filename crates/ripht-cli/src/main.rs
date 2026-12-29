//! The `ripht` command-line executable.
//!
//! `ripht` embeds PHP directly, so it serves as both an application host and a
//! drop-in `php` command (when invoked as `php` via `ripht setup`, or through
//! `ripht run`).
//!
//! # Commands
//!
//! - **Running PHP:** `php` / `ripht run` execute scripts, `-r` one-liners,
//!   `-l` syntax checks, `--trace` function traces, and the `php -S`
//!   development server. `ripht composer` runs the Composer in Ripht.
//! - **Serving apps:** `ripht serve` runs a Composer PHP application behind a
//!   managed worker pool; `ripht doctor` checks build agreement, Composer
//!   requirements, and a live probe request; `ripht ext list` and
//!   `ripht ext check` inspect PHP extensions.
//! - **Managing PHP builds:** `ripht use` selects a PHP branch, version, or
//!   custom build for the current project or globally. On macOS and Linux,
//!   `ripht builds`, `ripht add`, `ripht remove`, `ripht clean`, `ripht build`,
//!   `ripht app`, `ripht setup`, and `ripht spc` manage installed builds,
//!   custom static-php-cli builds, and application bundles. On Windows,
//!   `ripht run` uses the PHP built into `ripht.exe`, `ripht setup --from`
//!   installs an unpacked release build, and `ripht use` installs a PHP prefix
//!   for Cargo.
//!
//! # Startup order
//!
//! The same binary plays three roles: the CLI frontend, a pool worker for
//! `ripht serve` / `ripht doctor` / `php -S`, and a PHP child started by
//! `ripht_process_run`. Before parsing normal CLI flags, `main` keeps PHP
//! children and workers out of CLI parsing: on macOS and Linux it
//! short-circuits `doctor --cargo`, resolves the selected PHP build via
//! [`handoff::enter`], handles early `composer`, `spc` and `build` commands, and enters
//! [`EngineProcess`]; on Windows it enters [`EngineProcess`] and worker mode
//! first, then leases the selected PHP build via [`handoff::enter`].

#![deny(clippy::disallowed_macros, clippy::print_stdout)]

use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::builder::{OsStringValueParser, PossibleValuesParser, TypedValueParser};
use clap::error::ErrorKind;
use clap::{Arg, Args, Parser, Subcommand, ValueEnum};
use ripht::ForwardedHeader;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::advanced::extension::exit_by_signal;
use ripht::advanced::extension::{ChildBoot, EngineProcess, FingerprintSecret};
use ripht::command::php;
use ripht::config::{
    MAX_BODY_BYTES, ValueError, parse_count, parse_duration, parse_network, parse_size,
};
use serde::Serialize;

mod app;
mod build_args;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod build_commands;
mod bundled;
mod composer;
#[cfg(feature = "console")]
mod console;
mod engine;
mod handoff;
mod host;
mod locations;
mod made_by;
#[cfg(any(windows, test))]
mod prefix_store;
mod problem;
mod project;
mod release;
mod replace;
mod run;
mod setup;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod spc;
#[cfg(all(unix, feature = "console"))]
mod terminal_signals;
mod unusable_build;
mod waiting;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_use;

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
use problem::CliProblemCode;
use problem::{CommandName, JsonProblem, Problem, ProblemPhase};

const DEFAULT_PROBE_PATH: &str = "/";
/// Time limit for a program that may be starting for the first time, when macOS
/// checks its file before it runs.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const FIRST_START_TIMEOUT: Duration = Duration::from_secs(30);

/// Counts Rust heap allocations so `ripht_process_memory()` can report Rust
/// memory alongside process RSS. Must be a `static` for `#[global_allocator]`.
#[global_allocator]
static ALLOCATOR: ripht::alloc::CountingAllocator<std::alloc::System> =
    ripht::alloc::CountingAllocator::new(std::alloc::System);

#[derive(Debug, Parser)]
#[command(
    name = "ripht",
    version,
    about = "PHP-first application host",
    after_help = "Set RIPHT_DEBUG=1 to see the technical cause of an error.",
    arg_required_else_help = true
)]
struct Cli {
    /// Configuration file; otherwise discover ripht.toml for this command.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: CommandKind,
}

/// `--config` left out of the help of a command that reads no project.
fn unused_config() -> Arg {
    Arg::new("config")
        .long("config")
        .global(true)
        .hide(true)
        .value_parser(clap::value_parser!(PathBuf))
}

#[derive(Debug, Subcommand)]
enum CommandKind {
    /// Run PHP code or a PHP script.
    Run(run::RunArgs),
    /// Run bundled Composer using the selected PHP build.
    ///
    /// Run ripht composer list for Composer's commands. On Windows, Composer runs on the PHP
    /// inside ripht.exe.
    #[cfg(feature = "composer")]
    #[command(override_usage = "ripht [--config <PATH>] composer [ARGS]...")]
    Composer,
    /// Serve a PHP application.
    Serve(Box<ServeArgs>),
    /// Show or select the PHP build for this project.
    Use(build_args::UseArgs),
    /// List installed PHP builds.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "List installed PHP builds (not available on this platform)")
    )]
    Builds(build_args::BuildsArgs),
    /// Install a PHP build from a tarball or directory.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(
            about = "Install a PHP build from a tarball or directory (not available on this platform)"
        )
    )]
    Add(build_args::AddArgs),
    /// Remove an installed PHP build by name.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "Remove an installed PHP build by name (not available on this platform)")
    )]
    Remove(build_args::RemoveArgs),
    /// Remove unused PHP builds.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "Remove unused PHP builds (not available on this platform)")
    )]
    Clean(build_args::CleanArgs),
    /// Set up the php command.
    #[command(arg(unused_config()))]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "Install the PHP build of an unpacked release")
    )]
    Setup(build_args::SetupArgs),
    /// Run an installed static-php-cli
    ///
    /// Download static-php-cli 3.x for your system from
    /// https://static-php.dev/en/guide/installation.html. Save the executable
    /// as spc. If using the PHAR, PHP 8.4 or later must be on PATH.
    ///
    ///   chmod +x ./spc
    ///   export RIPHT_SPC="$PWD/spc"
    ///   ripht spc --version
    ///
    /// Run ripht spc --help for static-php-cli's commands and options.
    #[command(
        override_usage = "ripht spc [ARGS]...",
        verbatim_doc_comment,
        arg(unused_config())
    )]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "Run an installed static-php-cli (not available on this platform)")
    )]
    Spc,
    /// Build and install a custom PHP build.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        command(about = "Build and install a custom PHP build (not available on this platform)")
    )]
    Build(build_args::BuildArgs),
    /// Pack or unpack a PHP application bundle.
    #[command(subcommand, arg_required_else_help = true, arg(unused_config()))]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        allow(dead_code, reason = "application bundles require macOS or Linux"),
        command(
            about = "Pack or unpack a PHP application bundle (not available on this platform)"
        )
    )]
    App(app::AppCommand),
    /// List or check the PHP extensions in the selected build.
    Ext(ExtArgs),
    /// Check the PHP build for Cargo or an application.
    Doctor(DoctorArgs),
}

#[cfg(any(unix, feature = "composer"))]
impl CommandKind {
    /// Whether another program gets the arguments that follow the command.
    const fn passes_arguments_on(&self) -> bool {
        match self {
            #[cfg(feature = "composer")]
            Self::Composer => true,
            Self::Spc => true,
            _ => false,
        }
    }
}

/// Splits `arguments` after a command that passes the rest on. Clap would interpret their flags
/// and remove `--`.
#[cfg(any(unix, feature = "composer"))]
fn split_passed_on(arguments: &[OsString]) -> Option<(Cli, &[OsString])> {
    if php::is_php_name(arguments.first()?) {
        return None;
    }
    (2..=arguments.len().min(4)).find_map(|end| {
        let (command, passed_on) = arguments.split_at(end);
        let cli = Cli::try_parse_from(command).ok()?;
        cli.command
            .passes_arguments_on()
            .then_some((cli, passed_on))
    })
}

const FORWARDED_HEADERS: [ForwardedHeader; 4] = [
    ForwardedHeader::For,
    ForwardedHeader::Host,
    ForwardedHeader::Proto,
    ForwardedHeader::Port,
];

#[derive(Debug, Args)]
#[command(
    after_help = "Trace precedence: any --trace flags replace the resolved lower-precedence include list, and any --trace-exclude flags replace the resolved lower-precedence exclude list. Omitting either flag preserves that list. Use include = [] or exclude = [] in ripht.toml or [] in RIPHT_SERVE_TRACE_INCLUDE or RIPHT_SERVE_TRACE_EXCLUDE to clear a list."
)]
struct ServeArgs {
    /// Application root containing the public directory and front controller.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Public directory relative to the application root.
    #[arg(long, value_name = "DIR", value_parser = OsStringValueParser::new().map(slash_separated))]
    public: Option<PathBuf>,
    /// Front-controller script relative to the application root (for example, public/index.php).
    #[arg(long, value_name = "FILE", value_parser = OsStringValueParser::new().map(slash_separated))]
    front_controller: Option<PathBuf>,
    /// Directory containing installed PHP builds.
    #[arg(long, hide_short_help = true)]
    build_store: Option<PathBuf>,
    /// IP address or localhost, with a port.
    #[arg(long)]
    address: Option<String>,
    /// Number of PHP worker processes.
    #[arg(long, value_parser = worker_count)]
    workers: Option<u32>,
    /// End a PHP request that takes longer than this duration (default: 30s).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    request_timeout: Option<Duration>,
    /// Close a client connection without an active request after this duration (default: 75s).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration, hide_short_help = true)]
    connection_idle_timeout: Option<Duration>,
    /// Close a client connection that reads no response bytes for this duration (default: 60s).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    write_timeout: Option<Duration>,
    /// Client connections open at once (default: 1024).
    #[arg(long, value_name = "COUNT", value_parser = connection_count)]
    max_connections: Option<NonZeroUsize>,
    /// Largest request body, at most 128M (default: 128M).
    #[arg(long, value_name = "SIZE", value_parser = body_size)]
    request_body_limit: Option<NonZeroUsize>,
    /// Bytes all request bodies share while arriving; if below the limit, the limit is used (default: four times the limit).
    #[arg(long, value_name = "SIZE", value_parser = budget_size, hide_short_help = true)]
    request_body_budget: Option<NonZeroUsize>,
    /// Stop reading a request body that sends nothing for this duration (default: 60s).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration, hide_short_help = true)]
    request_body_timeout: Option<Duration>,
    /// Largest buffered response, at most 128M (default: 128M).
    #[arg(long, value_name = "SIZE", value_parser = body_size, hide_short_help = true)]
    response_buffer_limit: Option<NonZeroUsize>,
    /// Bytes all buffered responses share; if below the limit, the limit is used (default: four times the limit).
    #[arg(long, value_name = "SIZE", value_parser = budget_size, hide_short_help = true)]
    response_buffer_budget: Option<NonZeroUsize>,
    /// Address or network of a reverse proxy whose forwarded headers are trusted; repeat for more.
    #[arg(long = "trusted-proxy", value_name = "NETWORK", value_parser = network)]
    trusted_proxy: Vec<String>,
    /// Header that a trusted proxy sets; repeat for more.
    #[arg(
        long = "trusted-proxy-header",
        value_name = "NAME",
        ignore_case = true,
        value_parser = PossibleValuesParser::new(FORWARDED_HEADERS.map(ForwardedHeader::name))
    )]
    trusted_proxy_header: Vec<String>,
    /// Static method called in PHP child processes (for example, App\Task::run).
    #[arg(long, value_name = "CLASS::METHOD", value_parser = child_entry)]
    child_entry: Option<String>,
    /// Function pattern to include in request traces; repeat for more patterns.
    #[arg(long = "trace", value_name = "PATTERN")]
    trace: Vec<String>,
    /// Function pattern to exclude from request traces; repeat for more patterns.
    #[arg(long = "trace-exclude", value_name = "PATTERN")]
    trace_exclude: Vec<String>,
    /// PHP INI directive passed to workers, overriding [php.ini]; repeat for more.
    #[arg(short = 'd', long = "define", value_name = "NAME[=VALUE]", value_parser = php_ini_define)]
    define: Vec<(String, String)>,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer", value_name = "PATH")]
    composer: Option<PathBuf>,
    /// Log output format; auto uses compact output on a TTY and JSON otherwise.
    #[arg(long, value_enum, default_value_t = LogFormat::Auto)]
    log_format: LogFormat,
    /// Log filter directive, overriding `RUST_LOG`.
    #[arg(long, value_name = "DIRECTIVE")]
    log_level: Option<String>,
}

fn child_entry(value: &str) -> Result<String, String> {
    if ChildBoot::is_valid_entry(value) {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "invalid --child-entry `{value}`: expected Class::method or Namespace\\Class::method"
        ))
    }
}

/// A path inside the application, whose configuration takes only `/`.
fn slash_separated(path: OsString) -> PathBuf {
    match path.to_str() {
        Some(path) if cfg!(windows) => path.replace('\\', "/").into(),
        _ => path.into(),
    }
}

/// Parses a `-d NAME[=VALUE]` flag the same way `php` does (omitting `=VALUE`
/// defaults to `"1"`).
fn php_ini_define(define: &str) -> Result<(String, String), String> {
    let (name, value) = define.split_once('=').unwrap_or((define, "1"));
    if name.is_empty() {
        return Err("name the INI directive: -d NAME=VALUE".to_owned());
    }
    Ok((name.to_owned(), value.to_owned()))
}

fn worker_count(value: &str) -> Result<u32, ValueError> {
    parse_count(value, NonZeroU32::MAX).map(NonZeroU32::get)
}

fn connection_count(value: &str) -> Result<NonZeroUsize, ValueError> {
    parse_count(value, NonZeroUsize::MAX)
}

fn body_size(value: &str) -> Result<NonZeroUsize, ValueError> {
    parse_size(value, MAX_BODY_BYTES)
}

fn budget_size(value: &str) -> Result<NonZeroUsize, ValueError> {
    parse_size(value, NonZeroUsize::MAX)
}

fn network(value: &str) -> Result<String, String> {
    match parse_network(value) {
        Some(_) => Ok(value.to_owned()),
        None => Err("an IP address or network, such as 10.0.0.0/8".to_owned()),
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LogFormat {
    Auto,
    Compact,
    Json,
}

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
struct ExtArgs {
    #[command(subcommand)]
    command: ExtCommand,
}

#[derive(Debug, Args)]
struct ExtListArgs {
    /// Directory containing installed PHP builds.
    #[arg(long, hide_short_help = true)]
    build_store: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExtCheckArgs {
    /// Directory containing installed PHP builds.
    #[arg(long, hide_short_help = true)]
    build_store: Option<PathBuf>,
    /// Application root containing `composer.json`.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer", value_name = "PATH")]
    composer: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ExtCommand {
    /// List extensions in the selected PHP build.
    List(ExtListArgs),
    /// Check the selected PHP build against the application's Composer lock file.
    Check(ExtCheckArgs),
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Check the native PHP build Cargo will link from this directory.
    #[arg(long, conflicts_with_all = ["app", "public", "front_controller", "probe_path", "build_store", "dev", "composer", "child_entry"])]
    cargo: bool,
    /// Cargo manifest to check. Cargo configuration is read from the working directory.
    #[arg(long, requires = "cargo", value_name = "PATH")]
    manifest_path: Option<PathBuf>,
    /// Application root containing `composer.json`.
    #[arg(value_name = "APP", default_value = ".")]
    app: PathBuf,
    /// Public directory relative to the application root.
    #[arg(long, value_name = "DIR", value_parser = OsStringValueParser::new().map(slash_separated))]
    public: Option<PathBuf>,
    /// Front-controller script relative to the application root (for example, public/index.php).
    #[arg(long, value_name = "FILE", value_parser = OsStringValueParser::new().map(slash_separated))]
    front_controller: Option<PathBuf>,
    /// Request path used for the application probe (for example, /health).
    #[arg(long, default_value = DEFAULT_PROBE_PATH, value_name = "PATH")]
    probe_path: String,
    /// Directory containing installed PHP builds.
    #[arg(long, hide_short_help = true)]
    build_store: Option<PathBuf>,
    /// Include Composer require-dev platform requirements.
    #[arg(long)]
    dev: bool,
    /// Composer executable or PHAR used for the application platform check.
    #[arg(long = "composer", value_name = "PATH")]
    composer: Option<PathBuf>,
    /// Static method run in PHP child processes (for example, App\Task::run); not verified by doctor.
    #[arg(long, value_name = "CLASS::METHOD", value_parser = child_entry)]
    child_entry: Option<String>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

const CLI_SCHEMA: &str = "ripht.cli";
const CLI_SCHEMA_VERSION: u32 = 3;

#[derive(Serialize)]
struct CliResponse<'a, T> {
    schema: &'static str,
    schema_version: u32,
    command: CommandName,
    ok: bool,
    data: Option<T>,
    error: Option<JsonProblem<'a>>,
}

#[derive(Debug)]
struct JsonAlreadyRendered;

impl std::fmt::Display for JsonAlreadyRendered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON output was already rendered")
    }
}

impl Error for JsonAlreadyRendered {}

/// Entry point on macOS and Linux.
///
/// Before entering normal CLI dispatch:
/// 1. Short-circuits `ripht doctor --cargo` so it never triggers PHP handoff.
/// 2. Runs [`handoff::enter`] to `exec` into the selected PHP build's worker
///    binary while the process is still single-threaded.
/// 3. Passes `ripht composer`, `ripht spc` and `ripht build` through before starting the engine.
/// 4. Calls [`EngineProcess::enter`], which immediately boots PHP children
///    spawned by `ripht_process_run` without reaching CLI parsing.
/// 5. Enters [`serve_as_worker`] when launched as a host worker process.
///
/// Every way out gives the terminal back and closes open runtime-floor handles.
/// If a run stopped on `SIGINT` or `SIGTERM`, the process exits via that signal.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().collect();
    if !ripht::worker::is_worker_or_child()
        && arguments
            .first()
            .is_some_and(|argv0| !php::is_php_name(argv0))
        && arguments.iter().any(|argument| argument == "--cargo")
        && let Ok(Cli {
            command: CommandKind::Doctor(args),
            ..
        }) = Cli::try_parse_from(&arguments)
        && args.cargo
    {
        return exit_code(host::doctor::run_cargo(args).map(|()| ExitCode::SUCCESS));
    }
    let build = match handoff::enter(&arguments) {
        Ok(build) => build,
        Err(problem) => return preflight_failed(&arguments, *problem),
    };
    if !ripht::worker::is_worker_or_child() {
        if let Some((cli, arguments)) = split_passed_on(&arguments) {
            let ended = match cli.command {
                #[cfg(feature = "composer")]
                CommandKind::Composer => composer::bundled::execute(arguments),
                _ => spc::execute(arguments),
            };
            return exit_code(ended.map_err(|problem| problem as Box<dyn Error>));
        }
        if arguments
            .first()
            .is_some_and(|argv0| !php::is_php_name(argv0))
            && arguments
                .iter()
                .skip(1)
                .take(3)
                .any(|value| value == "build")
            && let Ok(Cli {
                config,
                command: CommandKind::Build(args),
            }) = Cli::try_parse_from(&arguments)
        {
            return exit_code(
                build_commands::build(args, config.as_deref()).map(|()| ExitCode::SUCCESS),
            );
        }
    }
    let process = match engine::engine_extensions()
        .map_err(Box::<dyn Error>::from)
        .and_then(|registered| EngineProcess::enter(registered).map_err(Box::from))
    {
        Ok(process) => process,
        Err(error) => {
            Problem::startup(error.as_ref()).print_stderr();

            return ExitCode::FAILURE;
        }
    };
    #[cfg(feature = "console")]
    process.before_forced_exit(terminal_signals::close_consoles);

    if ripht::advanced::serve::php_worker::is_worker_process() {
        let code = exit_code(
            serve_as_worker(
                &process,
                build.as_ref().and_then(handoff::LeasedBuild::php_binary),
            )
            .map(|()| ExitCode::SUCCESS)
            .map_err(php_diagnostic),
        );

        drop(process);

        return code;
    }

    let outcome = dispatch(
        &arguments,
        CommandContext {
            process: &process,
            build: build.as_ref(),
        },
    );

    #[cfg(feature = "console")]
    terminal_signals::close_consoles();

    if let Err(error) = &outcome
        && let Some(run::SignalExit(stop)) = error.downcast_ref::<run::SignalExit>()
    {
        process.shutdown(Duration::ZERO);
        exit_by_signal(stop.signal);
    }

    let code = exit_code(outcome);

    process.shutdown(Duration::ZERO);

    code
}

/// Entry point on Windows.
///
/// Enters [`EngineProcess`] with the runtime floor, then either runs as a host
/// worker or leases the selected PHP build for `ripht serve` and
/// `ripht doctor` via [`handoff::enter`]. Drops `process` before returning so
/// open floor handles are closed cleanly.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() -> ExitCode {
    let process = match engine::engine_extensions()
        .map_err(Box::<dyn Error>::from)
        .and_then(|registered| EngineProcess::enter(registered).map_err(Box::from))
    {
        Ok(process) => process,
        Err(error) => {
            Problem::startup(error.as_ref()).print_stderr();

            return ExitCode::FAILURE;
        }
    };

    if ripht::advanced::serve::php_worker::is_worker_process() {
        let code = exit_code(
            serve_as_worker(&process, None)
                .map(|()| ExitCode::SUCCESS)
                .map_err(php_diagnostic),
        );

        drop(process);

        return code;
    }

    let arguments: Vec<_> = std::env::args_os().collect();
    let build = match handoff::enter(&arguments) {
        Ok(build) => build,
        Err(problem) => return preflight_failed(&arguments, *problem),
    };
    let code = exit_code(dispatch(
        &arguments,
        CommandContext {
            process: &process,
            build: build.as_ref(),
        },
    ));

    drop(build);
    drop(process);

    code
}

/// Reports a PHP build-selection failure before dispatch in the form the command
/// reports its own: the JSON of `ripht doctor --json` and the log of `ripht serve`.
fn preflight_failed(arguments: &[std::ffi::OsString], problem: Problem) -> ExitCode {
    match Cli::try_parse_from(arguments).map(|cli| cli.command) {
        Ok(CommandKind::Doctor(args)) if args.json => exit_code(Err(render_problem(
            true,
            CommandName::Doctor,
            Some(ProblemPhase::Build),
            problem,
        ))),
        Ok(CommandKind::Serve(args)) => {
            exit_code(Err(host::serve::log_failed_start(&args, problem)))
        }
        _ => {
            problem.print_stderr();
            ExitCode::FAILURE
        }
    }
}

/// Runs the worker half of `ripht serve`, `ripht doctor`, and `php -S`.
///
/// Children that `ripht_process_run` starts load the Composer autoload file that
/// the development server names, or the one of the application root, where the
/// host starts every other worker.
/// Mints a per-worker ephemeral [`FingerprintSecret`] that its
/// PHP children get out of band.
fn serve_as_worker(
    process: &EngineProcess,
    php_binary: Option<&std::path::Path>,
) -> Result<(), Box<dyn Error>> {
    let autoload = ripht::advanced::serve::take_worker_child_autoload()?;
    if let Some(entry) = ripht::advanced::serve::take_worker_child_entry()? {
        let autoload = match autoload {
            Some(file) => Some(file),
            None => run::child_autoload(&std::env::current_dir()?).ok(),
        };
        if let Some(autoload) = autoload {
            process.child_boot(ChildBoot::new(autoload, entry))?;
        }
    }

    process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;

    if ripht::advanced::serve::is_development_worker() {
        return Ok(ripht::advanced::serve::run_development_worker_in(process)?);
    }
    Ok(ripht::advanced::serve::run_application_worker_in_with_php_binary(process, php_binary)?)
}

struct CommandContext<'a> {
    process: &'a EngineProcess,
    build: Option<&'a handoff::LeasedBuild>,
}

impl CommandContext<'_> {
    fn php_binary(&self) -> Option<&std::path::Path> {
        self.build.and_then(handoff::LeasedBuild::php_binary)
    }
}

/// Dispatches CLI arguments, routing `php` invocations and `ripht run` directly
/// to PHP's option parser so flags like `-h` and `--` follow `php` semantics
/// rather than clap's.
fn dispatch(
    arguments: &[std::ffi::OsString],
    context: CommandContext<'_>,
) -> Result<ExitCode, Box<dyn Error>> {
    if let Some(argv0) = arguments.first()
        && php::is_php_name(argv0)
    {
        return run::execute_arguments(
            &arguments[1..],
            run::Invocation::Php(argv0),
            context.process,
            context.php_binary(),
        )
        .map_err(php_diagnostic);
    }
    if arguments.get(1).is_some_and(|command| command == "run") {
        return run::execute_arguments(
            &arguments[2..],
            run::Invocation::Run(&arguments[0]),
            context.process,
            context.php_binary(),
        )
        .map_err(php_diagnostic);
    }
    #[cfg(all(windows, feature = "composer"))]
    if let Some((cli, arguments)) = split_passed_on(arguments)
        && matches!(cli.command, CommandKind::Composer)
    {
        return composer::bundled::execute(arguments).map_err(|problem| problem as Box<dyn Error>);
    }

    match Cli::try_parse_from(arguments) {
        Ok(cli) => run(cli, context),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp
                    | ErrorKind::DisplayVersion
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            match error.print() {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
                result => result?,
            }
            Ok(ExitCode::from(error.exit_code() as u8))
        }
        Err(error) => {
            let problem = Problem::usage(&error, arguments);
            if problem::is_json_requested(arguments) {
                emit_json_response(CommandName::Cli, false, None::<()>, Some(problem.json()))?;
            } else {
                problem.print_stderr();
            }

            Ok(ExitCode::from(2))
        }
    }
}

#[derive(Debug)]
struct PhpDiagnostic(Box<dyn Error>);

impl std::fmt::Display for PhpDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl Error for PhpDiagnostic {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

fn php_diagnostic(error: Box<dyn Error>) -> Box<dyn Error> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if error.is::<run::SignalExit>() {
        return error;
    }
    if error.is::<Problem>() {
        return error;
    }
    Box::new(PhpDiagnostic(error))
}

fn exit_code(outcome: Result<ExitCode, Box<dyn Error>>) -> ExitCode {
    match outcome {
        Ok(code) => code,
        Err(error) => {
            let serve_rendered = error
                .downcast_ref::<host::serve::ServeErrorRendered>()
                .is_some();

            if serve_rendered || error.is::<JsonAlreadyRendered>() {
                return ExitCode::FAILURE;
            }
            if let Some(diagnostic) = error.downcast_ref::<PhpDiagnostic>() {
                let _ = writeln!(io::stderr().lock(), "error: {diagnostic}");
            } else if let Some(problem) = error.downcast_ref::<Problem>() {
                problem.print_stderr();
            } else if let Some(problem) = Problem::from_library(error.as_ref()) {
                problem.print_stderr();
            } else {
                Problem::unexplained(
                    error.as_ref(),
                    cfg!(feature = "test-support")
                        && problem::is_env_enabled("RIPHT_STRICT_ERRORS"),
                )
                .print_stderr();
            }

            ExitCode::FAILURE
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run(cli: Cli, context: CommandContext<'_>) -> Result<ExitCode, Box<dyn Error>> {
    let config_file = cli.config.as_deref();
    let extensions = context.process.registered();

    match cli.command {
        CommandKind::Run(args) => {
            run::execute(args, context.process, context.php_binary()).map_err(php_diagnostic)
        }
        #[cfg(feature = "composer")]
        CommandKind::Composer => {
            composer::bundled::execute(&[]).map_err(|problem| problem as Box<dyn Error>)
        }
        CommandKind::Serve(args) => host::serve::run(*args, config_file, extensions, context.build),
        CommandKind::Use(args) => build_commands::select(args, config_file),
        CommandKind::Builds(args) => {
            build_commands::execute(CommandName::Builds, args.options, config_file, |session| {
                session.list(args.verify)
            })
        }
        CommandKind::Add(args) => {
            build_commands::execute(CommandName::Add, args.options, config_file, |session| {
                session.add(&args.path, args.ripht.as_deref())
            })
        }
        CommandKind::Remove(args) => {
            build_commands::execute(CommandName::Remove, args.options, config_file, |session| {
                session.remove(&args.name)
            })
        }
        CommandKind::Clean(args) => {
            build_commands::execute(CommandName::Clean, args.options, config_file, |session| {
                session.clean(args.dry_run)
            })
        }
        CommandKind::Setup(args) => build_commands::setup(args).map(|()| ExitCode::SUCCESS),
        CommandKind::Spc => spc::execute(&[]).map_err(|problem| problem as Box<dyn Error>),
        CommandKind::Build(args) => {
            build_commands::build(args, config_file).map(|()| ExitCode::SUCCESS)
        }
        CommandKind::App(command) => command
            .execute()
            .map(|()| ExitCode::SUCCESS)
            .map_err(|problem| problem as Box<dyn Error>),
        CommandKind::Ext(args) => host::ext::run(args, config_file).map(|()| ExitCode::SUCCESS),
        CommandKind::Doctor(args) => {
            host::doctor::run(args, config_file, extensions, context.build)
                .map(|()| ExitCode::SUCCESS)
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn run(cli: Cli, context: CommandContext<'_>) -> Result<ExitCode, Box<dyn Error>> {
    match cli.command {
        CommandKind::Run(args) => run::execute(args, context.process, None).map_err(php_diagnostic),
        #[cfg(feature = "composer")]
        CommandKind::Composer => {
            composer::bundled::execute(&[]).map_err(|problem| problem as Box<dyn Error>)
        }
        CommandKind::Serve(args) => host::serve::run(
            *args,
            cli.config.as_deref(),
            context.process.registered(),
            context.build,
        ),
        CommandKind::Use(args) => windows_use::select(args, cli.config.as_deref()),
        CommandKind::Builds(args) => {
            Err(unsupported_command(args.options.json, CommandName::Builds))
        }
        CommandKind::Add(args) => Err(unsupported_command(args.options.json, CommandName::Add)),
        CommandKind::Remove(args) => {
            Err(unsupported_command(args.options.json, CommandName::Remove))
        }
        CommandKind::Clean(args) => Err(unsupported_command(args.options.json, CommandName::Clean)),
        CommandKind::Setup(args) => setup_from_release(args),
        CommandKind::Spc => Err(unsupported_command(false, CommandName::Spc)),
        CommandKind::Build(args) => Err(unsupported_command(args.options.json, CommandName::Build)),
        CommandKind::App(_) => Err(Box::new(Problem::reported(
            CliProblemCode::UnsupportedPlatform,
            "`ripht app` requires macOS or Linux",
        ))),
        CommandKind::Ext(args) => {
            host::ext::run(args, cli.config.as_deref()).map(|()| ExitCode::SUCCESS)
        }
        CommandKind::Doctor(args) if args.cargo => {
            host::doctor::run_cargo(args).map(|()| ExitCode::SUCCESS)
        }
        CommandKind::Doctor(args) => host::doctor::run(
            args,
            cli.config.as_deref(),
            context.process.registered(),
            context.build,
        )
        .map(|()| ExitCode::SUCCESS),
    }
}

/// Handles `ripht setup --from <DIR>` on Windows, installing the unpacked
/// release's PHP build (the Windows installer places `ripht.exe` and `php.exe`
/// itself).
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn setup_from_release(args: build_args::SetupArgs) -> Result<ExitCode, Box<dyn Error>> {
    let Some(source) = args.from.as_deref() else {
        return Err(command_error(
            args.json,
            CommandName::Setup,
            CliProblemCode::SetupReleaseMissing,
            Some(ProblemPhase::Inputs),
            "On Windows, `ripht setup` installs an unpacked release: pass --from <DIR>.".to_owned(),
        ));
    };
    if args.bin.is_some() {
        return Err(command_error(
            args.json,
            CommandName::Setup,
            CliProblemCode::SetupBinUnsupported,
            Some(ProblemPhase::Inputs),
            "On Windows, `ripht setup` installs no commands; remove --bin.".to_owned(),
        ));
    }
    setup::install(source, None, args.json, args.replace_existing).map(|()| ExitCode::SUCCESS)
}

/// Builds the `unsupported_platform` JSON error for commands that are only
/// available on macOS and Linux. `label` is the command's `ripht.cli` name.
#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
fn unsupported_platform(label: CommandName) -> JsonProblem<'static> {
    JsonProblem::reported(
        CliProblemCode::UnsupportedPlatform,
        format!(
            "`ripht {}` requires macOS or Linux. On Windows, PHP comes in the release zip: unpack it and run `ripht setup --from <release-dir>`.",
            label.display_name()
        ),
        None,
    )
}

/// Formats [`unsupported_platform`] as either stderr text or a JSON error
/// response depending on `json`.
#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
fn unsupported_command(json: bool, label: CommandName) -> Box<dyn Error> {
    let refusal = unsupported_platform(label);

    command_error(
        json,
        label,
        problem::ProblemCode::Library(refusal.code),
        None,
        refusal.message.into_owned(),
    )
}

fn emit_json_response<T: Serialize>(
    command: CommandName,
    ok: bool,
    data: Option<T>,
    error: Option<JsonProblem<'_>>,
) -> Result<(), Box<dyn Error>> {
    let response = CliResponse {
        schema: CLI_SCHEMA,
        schema_version: CLI_SCHEMA_VERSION,
        command,
        ok,
        data,
        error,
    };
    write_stdout(|stdout| {
        serde_json::to_writer_pretty(&mut *stdout, &response).map_err(|error| {
            io::Error::new(error.io_error_kind().unwrap_or(io::ErrorKind::Other), error)
        })?;
        writeln!(stdout)
    })?;
    Ok(())
}

fn write_stdout(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match write(&mut stdout).and_then(|()| stdout.flush()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

fn command_error(
    json: bool,
    command: CommandName,
    code: impl Into<problem::ProblemCode>,
    phase: Option<ProblemPhase>,
    message: String,
) -> Box<dyn Error> {
    render_problem(json, command, phase, Problem::reported(code, message))
}

fn render_problem(
    json: bool,
    command: CommandName,
    phase: Option<ProblemPhase>,
    problem: Problem,
) -> Box<dyn Error> {
    if !json {
        return Box::new(problem);
    }

    match emit_json_response(
        command,
        false,
        None::<()>,
        Some(problem.json().phase(phase)),
    ) {
        Ok(()) => Box::new(JsonAlreadyRendered),
        Err(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn a_php_error_keeps_only_the_cause_its_text_leaves_out() {
        #[derive(Debug)]
        struct Unreadable(io::Error);

        impl std::fmt::Display for Unreadable {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("php.ini cannot be read")
            }
        }

        impl Error for Unreadable {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&self.0)
            }
        }

        let error = php_diagnostic(Box::new(Unreadable(io::Error::other("the disk is full"))));

        assert_eq!(error.to_string(), "php.ini cannot be read");
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("the disk is full")
        );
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
        for args in [
            vec!["ripht", "add", "--json"],
            vec!["ripht", "add", "--build-store", "store"],
            vec!["ripht", "use", "--global"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn a_command_this_platform_lacks_says_what_to_use_instead() {
        let refusal = unsupported_platform(CommandName::ExtList);

        assert_eq!(refusal.code, CliProblemCode::UnsupportedPlatform.as_str());
        assert_eq!(
            refusal.message,
            "`ripht ext list` requires macOS or Linux. On Windows, PHP comes in the release zip: unpack it and run `ripht setup --from <release-dir>`."
        );
        assert_eq!(
            unsupported_command(false, CommandName::Doctor).to_string(),
            unsupported_platform(CommandName::Doctor).message
        );
        assert!(
            unsupported_command(true, CommandName::Serve)
                .downcast_ref::<JsonAlreadyRendered>()
                .is_some()
        );
    }

    #[test]
    fn help_marks_the_commands_this_platform_cannot_run() {
        let help = Cli::command().render_help().to_string();
        let marked = help.matches("(not available on this platform)").count();
        let expected = if cfg!(any(target_os = "macos", target_os = "linux")) {
            0
        } else {
            7
        };

        assert_eq!(marked, expected, "{help}");
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn host_commands_refuse_instead_of_running() {
        let process =
            EngineProcess::enter(engine::engine_extensions().expect("the engine extensions build"))
                .expect("this test enters the engine process once");

        let refusal = |argv: &[&str]| {
            run(
                Cli::try_parse_from(argv).unwrap(),
                CommandContext {
                    process: &process,
                    build: None,
                },
            )
            .unwrap_err()
            .to_string()
        };

        for (argv, label) in [
            (&["ripht", "builds"][..], CommandName::Builds),
            (&["ripht", "clean"], CommandName::Clean),
            (&["ripht", "add", "build"], CommandName::Add),
            (&["ripht", "remove", "cedar"], CommandName::Remove),
            (&["ripht", "build", "craft.yml"], CommandName::Build),
            (&["ripht", "spc"], CommandName::Spc),
        ] {
            assert_eq!(refusal(argv), unsupported_platform(label).message);
        }
        for (argv, message) in [
            (
                &["ripht", "app", "unpack", "a", "--cache", "b"][..],
                "`ripht app` requires macOS or Linux",
            ),
            (&["ripht", "setup"], "pass --from <DIR>"),
            (
                &["ripht", "setup", "--from", "a", "--bin", "b"],
                "remove --bin",
            ),
        ] {
            let refusal = refusal(argv);
            assert!(refusal.contains(message), "{refusal}");
        }
    }
}
