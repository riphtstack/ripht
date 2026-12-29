//! Drop-in `php` and `ripht run` execution: scripts, one-liners, linting,
//! function tracing, and the `php -S` development server.
//!
//! When `ripht` is invoked as `php` (or `php8.5`, `php85`, etc.) or as
//! `ripht run`, this module parses PHP's CLI flags directly through
//! `ripht::command::Command` rather than clap, preserving `php`'s own `-h`
//! usage output, exit codes, and diagnostics:
//!
//! - Scripts, `-r` one-liners, `-B`/`-R`/`-F`/`-E`, `-a` interactive shell,
//!   `-l` syntax linting, and reflection flags run directly on the embedded
//!   PHP engine.
//! - `ripht run --trace=PATTERN` and `--trace-exclude=PATTERN` enable function
//!   tracing and render the call tree to `stderr` after execution.
//! - `php -S host:port [-t docroot] [router.php]` launches
//!   `ripht::advanced::serve::DevelopmentServer` with stock `php -S` startup
//!   checks, log format, `PHP_CLI_SERVER_WORKERS` support, and signal handling.

use std::error::Error;
use std::ffi::{OsStr, OsString};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use ripht::Engine;
use ripht::advanced::app::{locate_composer_from, parse_composer};
use ripht::advanced::execution::SapiConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ripht::advanced::extension::SignalStop;
use ripht::advanced::extension::{ChildBoot, EngineProcess, FingerprintSecret};
use ripht::command::{
    self, Command, CommandAction, CommandExecutionError, CommandParseError, CommandStartup,
};
use ripht::execution::{CliRequestError, ExecutionError, FunctionTrace};

const MAX_DISPLAY_NODES: usize = 200;
const MAX_DISPLAY_DEPTH: u32 = 32;

/// `ripht run` takes php-cli's arguments as `php` does, so `main` hands them
/// over raw; this definition gives `ripht help run` its text.
#[derive(Debug, Args)]
#[command(
    disable_help_flag = true,
    after_help = "Trace one command: place repeatable --trace PATTERN and --trace-exclude PATTERN before the PHP action. Example: ripht run --trace='App\\*' script.php\nChild processes: pass --child-entry CLASS::METHOD (for example, App\\Task::run) to enable ripht_process_run with the project's vendor/autoload.php."
)]
pub(super) struct RunArgs {
    /// PHP options, a script, and its arguments.
    #[arg(value_name = "PHP_ARG", num_args = 0.., allow_hyphen_values = true, trailing_var_arg = true)]
    arguments: Vec<OsString>,
}

pub(super) fn execute(
    args: RunArgs,
    #[cfg(not(any(target_os = "macos", target_os = "linux")))] config_file: Option<&Path>,
    process: &EngineProcess,
    php_binary: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    if config_file.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ripht run accepts PHP -c for php.ini; Ripht --config applies to application commands",
        )
        .into());
    }
    let argv0 = std::env::args_os().next().unwrap_or_default();
    execute_arguments(
        &args.arguments,
        Invocation::Run(&argv0),
        process,
        php_binary,
    )
}

/// How PHP CLI arguments reached `ripht`: via `ripht run` or via a `php` symlink.
#[derive(Clone, Copy, Debug)]
pub(super) enum Invocation<'a> {
    /// `ripht run ARGS`; `argv0` as invoked.
    Run(&'a OsStr),
    /// `ripht` under a php name (see [`is_php_name`]); `argv0` as invoked.
    Php(&'a OsStr),
}

impl Invocation<'_> {
    /// The command name usage shows. php names itself by the base name it
    /// was run as when that was a path, and `php` otherwise.
    fn program(self) -> String {
        match self {
            Self::Run(_) => "ripht run".to_string(),
            Self::Php(argv0) if Path::new(argv0).components().count() > 1 => Path::new(argv0)
                .file_name()
                .unwrap_or(argv0)
                .to_string_lossy()
                .into_owned(),
            Self::Php(_) => "php".to_string(),
        }
    }

    /// The path `PHP_BINARY` names. Under a php name it is the path as
    /// invoked, which runs this binary as php again; under `ripht run`, a
    /// `php` beside the binary that resolves to it, else the binary itself.
    fn php_binary(self, managed: Option<&Path>) -> io::Result<PathBuf> {
        if let Some(path) = managed {
            return Ok(path.to_path_buf());
        }
        let executable = std::env::current_exe()?;
        Ok(match self {
            Self::Php(argv0) => invoked_path(argv0).unwrap_or(executable),
            Self::Run(argv0) => sibling_php(argv0, &executable).unwrap_or(executable),
        })
    }
}

/// Reports whether `argv0` looks like a PHP executable name (`php`, `php8.5`,
/// `php85`, etc., case-insensitively and ignoring `.exe` on Windows).
///
/// Rejects tool names such as `phpunit`, `php-cgi`, `php8.5-fpm`, and `phpize`.
pub(super) fn is_php_name(argv0: &OsStr) -> bool {
    let Some(name) = Path::new(argv0).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let name = if cfg!(windows) {
        name.strip_suffix(".exe").unwrap_or(&name)
    } else {
        &name
    };
    name.strip_prefix("php").is_some_and(|version| {
        version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    })
}

/// `argv0` as a path, found on `PATH` when it names no directory, as
/// php's `php_binary_init` finds it, but with its symlinks kept.
fn invoked_path(argv0: &OsStr) -> Option<PathBuf> {
    let invoked = Path::new(argv0);
    if invoked.components().count() > 1 {
        return std::path::absolute(invoked).ok();
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(invoked))
        .find(|candidate| crate::locations::is_executable(candidate))
        .and_then(|candidate| std::path::absolute(candidate).ok())
}

/// A `php` that resolves to the binary, beside it as invoked, as the OS
/// reports it, or as resolved. Linux reports the resolved path, so the
/// invoked directory is searched first.
fn sibling_php(argv0: &OsStr, executable: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(executable).ok()?;
    let name = format!("php{}", std::env::consts::EXE_SUFFIX);
    let invoked = invoked_path(argv0);
    [
        invoked.as_deref().and_then(Path::parent),
        executable.parent(),
        resolved.parent(),
    ]
    .into_iter()
    .flatten()
    .map(|directory| directory.join(&name))
    .find(|candidate| std::fs::canonicalize(candidate).is_ok_and(|target| target == resolved))
}

/// Runs `php -l` across multiple files, executing each file in its own request,
/// reporting unreadable files to `stderr`, and returning the last failure code
/// (`255` for syntax errors, `1` for missing files).
fn lint_each(
    paths: Vec<OsString>,
) -> Result<ripht::execution::ExecutionResult, CommandExecutionError> {
    let mut exit_status = 0;
    for path in paths {
        let lint = CommandAction::Lint {
            paths: vec![path.clone()],
        };
        match lint
            .prepare()
            .and_then(|prepared| prepared.execute_to_stdout())
        {
            Ok(result) => {
                if result.exit_status() != 0 {
                    exit_status = result.exit_status();
                }
            }
            Err(CommandExecutionError::Execution(ExecutionError::ScriptNotFound(_))) => {
                let _ = could_not_open(path.as_encoded_bytes());
                exit_status = 1;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(ripht::execution::ExecutionResult::new(
        200,
        exit_status,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ))
}

/// Prints PHP CLI's standard `"Could not open input file: <name>"` message to
/// `stderr` and returns exit code `1`.
fn could_not_open(name: &[u8]) -> ExitCode {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(b"Could not open input file: ");
    let _ = stderr.write_all(name);
    let _ = stderr.write_all(b"\n");
    ExitCode::from(1)
}

/// Parses and runs PHP CLI `arguments`, matching `php`'s usage output, option
/// errors, `-S` development server, `--trace` output, and exit status.
pub(super) fn execute_arguments(
    arguments: &[OsString],
    invocation: Invocation<'_>,
    process: &EngineProcess,
    php_binary: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    let program = invocation.program();
    if matches!(invocation, Invocation::Run(_))
        && arguments.first().is_some_and(|first| {
            first == "--config" || first.as_encoded_bytes().starts_with(b"--config=")
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ripht run accepts PHP -c for php.ini; Ripht --config applies to application commands",
        )
        .into());
    }
    // Ripht's trace and child-entry options belong to `ripht run`; php does not know them.
    let (child_entry, remaining);
    let parsed = match invocation {
        Invocation::Run(_) => {
            match extract_child_entry(arguments) {
                Ok((entry, rest)) => {
                    child_entry = entry;
                    remaining = rest;
                }
                Err(message) => {
                    let _ = writeln!(io::stderr(), "{message}");
                    return Ok(ExitCode::from(1));
                }
            }
            if let Some(entry) = child_entry.as_deref()
                && !ChildBoot::is_valid_entry(entry)
            {
                let _ = writeln!(
                    io::stderr(),
                    "Invalid --child-entry `{entry}`: expected Class::method or Namespace\\Class::method."
                );
                return Ok(ExitCode::from(1));
            }
            Command::parse_with_trace(&remaining)
        }
        Invocation::Php(_) => {
            child_entry = None;
            remaining = arguments.to_vec();
            Command::parse(&remaining)
        }
    };
    let command = match parsed {
        Ok(command) => command,
        Err(CommandParseError::Option(error)) => {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(&error.message());
            let _ = stderr.write_all(b"\n");
            print!("{}", command::usage(&program));
            return Ok(ExitCode::from(1));
        }
        Err(CommandParseError::Parameter(message)) => {
            println!("{message}");
            return Ok(ExitCode::from(1));
        }
        Err(error) => return Err(error.into()),
    };
    if command.action == CommandAction::Help {
        print!("{}", command::usage(&program));
        return Ok(ExitCode::SUCCESS);
    }
    let Command {
        action,
        mut startup,
        checked_script,
    } = command;
    if let CommandAction::Serve {
        address,
        document_root,
        router_script,
        ..
    } = action
    {
        return serve_development(
            &address,
            document_root.as_deref(),
            router_script.as_deref(),
            startup,
            invocation.php_binary(php_binary)?,
            process,
            child_entry.as_deref(),
        );
    }
    let trace = startup.trace.take();
    let trace_enabled = trace.is_some();
    let interactive = startup.interactive;
    let startup = configure(startup, trace_enabled, invocation.php_binary(php_binary)?)?;
    // php-cli takes the argument area for its process title once it has read
    // its arguments. Refused while another thread runs, and then
    // `cli_set_process_title()` warns, as on a platform without a title.
    // SAFETY: `ripht` read its arguments in `dispatch` and reads none after.
    let _ = unsafe { process.capture_process_title() };

    let working_dir = std::env::current_dir()?;
    let script = match &action {
        CommandAction::Script { path, .. } => Some(working_dir.join(path)),
        _ => None,
    };

    // Validate --child-entry autoload before starting PHP.
    let pending_child_boot = if let Some(entry) = child_entry.as_deref() {
        let base = match &script {
            Some(path) => path.parent().unwrap_or(working_dir.as_path()),
            None => working_dir.as_path(),
        };
        match directory_child_boot(base, entry) {
            Some(boot) => Some(boot),
            None => {
                let _ = writeln!(
                    io::stderr(),
                    "No vendor/autoload.php was found for --child-entry {entry}. Run `composer install` first."
                );
                return Ok(ExitCode::from(1));
            }
        }
    } else {
        None
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let signals = {
        process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;
        process.start(startup)?;
        // php ends silently on SIGINT or SIGTERM.
        process.announce_forced_exit(false);
        process.observe_signals()?
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;
        process.start(startup)?;
    }

    if let Some(trace) = trace {
        Engine::set_trace_patterns(&trace.into_patterns())?;
    }

    // php refuses -a while parsing when readline installed no shell, and
    // announces the shell before it opens any script.
    if interactive {
        if !Engine::has_interactive_shell() {
            println!("Interactive shell (-a) requires the readline extension.");
            return Ok(ExitCode::from(1));
        }
        print!("Interactive shell\n\n");
        io::stdout().flush()?;
    }
    if let Some(path) = &checked_script
        && std::fs::File::open(working_dir.join(path)).is_err()
    {
        return Ok(could_not_open(path.as_encoded_bytes()));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _capabilities = process.capability_scope()?;
    let result = match action {
        CommandAction::Lint { paths } if !paths.is_empty() => lint_each(paths),
        action => {
            let named = match &action {
                CommandAction::Script { path, .. } => path.clone(),
                _ => OsString::new(),
            };
            let prepared = match action.prepare() {
                Ok(prepared) => prepared,
                Err(CommandExecutionError::Request(CliRequestError::ScriptNotFound(_))) => {
                    return Ok(could_not_open(named.as_encoded_bytes()));
                }
                Err(error) => return Err(error.into()),
            };

            // `prepare` has confirmed the script exists, so its directory does too.
            if let Some(boot) = pending_child_boot {
                process.child_boot(boot)?;
            }

            prepared.execute_to_stdout()
        }
    };

    // Once a signal arrived, the exit is the signal's, whatever PHP returned.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(signal) = signals.settle() {
        return Err(SignalExit(signal).into());
    }

    // php-cli ends silently when a write to stdout fails (`| head`), with the
    // exit status the script reached.
    let result = match result {
        Err(CommandExecutionError::Delivery { result, .. }) => *result,
        result => result?,
    };

    if trace_enabled {
        let mut stderr = io::stderr().lock();

        match result.trace() {
            Some(trace) => {
                let _ = render_trace(&mut stderr, trace);
            }
            None => {
                let _ = writeln!(stderr, "\n--- Function trace unavailable ---");
            }
        }
    }

    Ok(ExitCode::from(command::exit_code(&result)))
}

/// Runs the `php -S` built-in development server on
/// [`DevelopmentServer`](ripht::advanced::serve::DevelopmentServer) until
/// `SIGINT`, `SIGTERM`, `SIGHUP`, or Windows `Ctrl-C`/`Ctrl-Break`/console close.
/// Under `nohup` it runs on through `SIGHUP`, as php does.
///
/// Validates the document root, bind address, and optional router script in
/// the same order and with the same error messages as stock `php -S`.
#[allow(
    clippy::disallowed_macros,
    reason = "The development server writes PHP-compatible diagnostics"
)]
fn serve_development(
    address: &OsStr,
    document_root: Option<&OsStr>,
    router: Option<&OsStr>,
    startup: CommandStartup,
    php_binary: PathBuf,
    process: &EngineProcess,
    child_entry: Option<&str>,
) -> Result<ExitCode, Box<dyn Error>> {
    use std::net::ToSocketAddrs;

    let document_root = match document_root {
        Some(root) => {
            let named = root.to_string_lossy();
            match std::fs::metadata(root) {
                Err(_) => {
                    eprintln!("Directory {named} does not exist.");
                    return Ok(ExitCode::from(1));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    eprintln!("{named} is not a directory.");
                    return Ok(ExitCode::from(1));
                }
                Ok(_) => std::fs::canonicalize(root)?,
            }
        }
        None => std::env::current_dir()?,
    };
    let given = address.to_string_lossy();
    let Some((host, port)) = server_address(&given) else {
        eprintln!("Invalid address: {given}");
        return Ok(ExitCode::from(1));
    };
    let shown = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let Some(socket) = (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
    else {
        eprintln!(
            "[{}] Failed to listen on {shown}:{port} (reason: no such host)",
            ripht::advanced::serve::DevelopmentServer::log_time()
        );
        return Ok(ExitCode::from(1));
    };
    // php reads `PHP_CLI_SERVER_WORKERS` with `atol` and forks only above one.
    let workers = std::env::var("PHP_CLI_SERVER_WORKERS")
        .ok()
        .and_then(|value| {
            let digits = value
                .trim_start()
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            value.trim_start()[..digits].parse::<u32>().ok()
        })
        .and_then(std::num::NonZeroU32::new)
        .unwrap_or(std::num::NonZeroU32::MIN);

    let mut server =
        ripht::advanced::serve::DevelopmentServer::new(socket, &document_root, startup, php_binary)
            .server_name(host)
            .workers(workers)
            .extensions(process.registered());
    if let Some(entry) = child_entry {
        if directory_child_boot(&document_root, entry).is_none() {
            eprintln!(
                "No vendor/autoload.php was found for --child-entry {entry}. Run `composer install` first."
            );
            return Ok(ExitCode::from(1));
        }
        server = server.child_entry(entry);
    }
    if let Some(router) = router {
        let path = std::path::absolute(router)?;
        if !path.is_file() {
            return Ok(could_not_open(router.as_encoded_bytes()));
        }
        server = server.router_script(path);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        use ripht::advanced::serve::{ServerSignal, ServerSignals, StopSignal};
        // Asked first: the listener takes the place of an ignored signal.
        #[cfg(unix)]
        let hangup_ignored = hangup_is_ignored()?;
        #[cfg(windows)]
        let hangup_ignored = false;
        let mut signals = ServerSignals::listen()?;
        let running = match server.start().await {
            Ok(running) => running,
            Err(error) => {
                eprintln!(
                    "[{}] Failed to listen on {shown}:{port} (reason: {error})",
                    ripht::advanced::serve::DevelopmentServer::log_time()
                );
                return Ok(ExitCode::from(1));
            }
        };
        eprintln!(
            "[{}] PHP {} Development Server (http://{shown}:{}) started",
            ripht::advanced::serve::DevelopmentServer::log_time(),
            ripht::execution::PHP_VERSION,
            running.local_address().port()
        );
        let control = running.control();
        let completion = running.wait();
        tokio::pin!(completion);
        let stop = loop {
            tokio::select! {
                result = &mut completion => {
                    result?;
                    return Ok(ExitCode::SUCCESS);
                }
                signal = signals.next() => match signal {
                    ServerSignal::Stop(stop) => break stop,
                    ServerSignal::Reload if hangup_ignored => {}
                    ServerSignal::Reload => break StopSignal::TerminalClosed,
                },
            }
        };
        control.request_shutdown(stop.shutdown_request()).await?;
        completion.await?;
        // php ends the server on SIGINT and is ended by SIGTERM and SIGHUP; each
        // drains first.
        match stop {
            #[cfg(unix)]
            StopSignal::Terminate => Err(SignalExit(SignalStop {
                signal: ripht::process::ObservedSignal::Terminate,
                deadline: std::time::Instant::now(),
            })
            .into()),
            // The status a shell reports for a program SIGHUP ended.
            #[cfg(unix)]
            StopSignal::TerminalClosed => Ok(ExitCode::from(129)),
            #[cfg(windows)]
            StopSignal::TerminalClosed => Ok(ExitCode::SUCCESS),
            StopSignal::Interrupt => Ok::<_, Box<dyn Error>>(ExitCode::SUCCESS),
        }
    })
}

/// Whether this process started with `SIGHUP` ignored, as `nohup` starts one.
#[cfg(unix)]
fn hangup_is_ignored() -> io::Result<bool> {
    // SAFETY: zeroes are a valid action, and without a new one `sigaction` only
    // writes the current one there.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(current.sa_sigaction == libc::SIG_IGN)
    }
}

/// php's `php_cli_server_parse_addr`: `host:port` or `[host]:port`, with a
/// port from 0 to 65535.
fn server_address(address: &str) -> Option<(&str, u16)> {
    let (host, port) = match address.strip_prefix('[') {
        Some(rest) => {
            let (host, rest) = rest.split_once(']')?;
            (host, rest.strip_prefix(':')?)
        }
        None => address.split_once(':')?,
    };
    Some((host, server_port(port)?))
}

/// A port as php reads it with `strtol`: leading whitespace and a sign are
/// accepted, nothing may follow the digits, and an empty port is 0.
fn server_port(port: &str) -> Option<u16> {
    if port.is_empty() {
        return Some(0);
    }
    let signed = port.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match signed.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, signed.strip_prefix('+').unwrap_or(signed)),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match digits.trim_start_matches('0') {
        "" => Some(0),
        _ if negative => None,
        value => value.parse().ok(),
    }
}

/// Marker error indicating the run ended due to `SIGINT` or `SIGTERM` so
/// `main` can drop [`EngineProcess`] and re-exit with that signal.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
pub(super) struct SignalExit(pub(super) SignalStop);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl fmt::Display for SignalExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ended by {:?}", self.0.signal)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Error for SignalExit {}

/// Extracts `--child-entry <CLASS::METHOD>` / `--child-entry=<CLASS::METHOD>`
/// before PHP argument parsing, stopping at `--`.
fn extract_child_entry(arguments: &[OsString]) -> Result<(Option<String>, Vec<OsString>), String> {
    let mut entry = None;
    let mut rest = Vec::with_capacity(arguments.len());
    let mut iter = arguments.iter().cloned();
    while let Some(arg) = iter.next() {
        let bytes = arg.as_encoded_bytes();
        if bytes == b"--" {
            rest.push(arg);
            rest.extend(iter);
            break;
        }
        if bytes == b"--child-entry" {
            let value = iter.next().ok_or_else(|| {
                "Missing value for --child-entry: expected Class::method or Namespace\\Class::method."
                    .to_owned()
            })?;
            let text = value.into_string().map_err(|_| {
                "Invalid --child-entry: expected UTF-8 Class::method or Namespace\\Class::method."
                    .to_owned()
            })?;
            entry = Some(text);
        } else if let Some(value) = bytes.strip_prefix(b"--child-entry=") {
            let text = std::str::from_utf8(value).map_err(|_| {
                "Invalid --child-entry: expected UTF-8 Class::method or Namespace\\Class::method."
                    .to_owned()
            })?;
            entry = Some(text.to_owned());
        } else {
            rest.push(arg);
        }
    }
    Ok((entry, rest))
}

/// Discovers the Composer `vendor/autoload.php` governing `directory` for
/// forked PHP children invoked with `entry`.
///
/// Returns `None` when outside a Composer project or before `composer install`
/// has generated `vendor/autoload.php`.
pub(super) fn directory_child_boot(directory: &Path, entry: &str) -> Option<ChildBoot> {
    let location = locate_composer_from(directory).ok()??;
    let project = parse_composer(&location).ok()?;
    let autoload = project.vendor_directory().join("autoload.php");

    autoload.is_file().then(|| ChildBoot::new(autoload, entry))
}

fn configure(
    startup: CommandStartup,
    trace_enabled: bool,
    php_binary: PathBuf,
) -> Result<SapiConfig, Box<dyn Error>> {
    let config = startup
        .sapi_config(&php_binary)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    // Below php.ini and `-d`, which may name another.
    #[cfg(windows)]
    let config = config.ini_default(
        "opcache.cache_id",
        ripht::advanced::serve::opcache_cache_id("", 0)?,
    );
    Ok(config.function_tracing(trace_enabled))
}

fn render_trace(writer: &mut impl Write, trace: &FunctionTrace) -> io::Result<()> {
    writeln!(
        writer,
        "\n--- Function trace ({} selected calls) ---",
        trace.calls()
    )?;

    if trace.nodes().is_empty() {
        writeln!(writer, "  no matching calls")?;
    }

    let nodes = trace.nodes();
    let mut children = vec![Vec::new(); nodes.len()];
    let mut roots = Vec::new();

    for (index, node) in nodes.iter().enumerate() {
        match node.parent {
            Some(parent) if parent < index => children[parent].push(index),
            _ => roots.push(index),
        }
    }

    let mut pending = roots
        .into_iter()
        .rev()
        .map(|index| (index, 0))
        .collect::<Vec<_>>();
    let mut displayed = 0;

    while displayed < MAX_DISPLAY_NODES {
        let Some((index, depth)) = pending.pop() else {
            break;
        };
        let node = &nodes[index];

        for _ in 0..depth.min(MAX_DISPLAY_DEPTH) {
            write!(writer, "  ")?;
        }

        if depth > MAX_DISPLAY_DEPTH {
            write!(writer, "… ")?;
        }

        match node.parent {
            Some(parent) => writeln!(
                writer,
                "#{index} [fiber {}, parent #{parent}] {} ({} ns)",
                node.fiber, node.name, node.elapsed_ns
            )?,
            None => writeln!(
                writer,
                "#{index} [fiber {}, root] {} ({} ns)",
                node.fiber, node.name, node.elapsed_ns
            )?,
        }

        pending.extend(
            children[index]
                .iter()
                .rev()
                .map(|child| (*child, depth + 1)),
        );
        displayed += 1;
    }

    let omitted = nodes.len() - displayed;
    if omitted > 0 {
        writeln!(writer, "  {omitted} recorded calls omitted from display")?;
    }

    if trace.is_truncated() {
        writeln!(writer, "  {} calls omitted by tracer", trace.dropped())?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_address_reads_its_port_as_php_strtol_does() {
        for (address, parsed) in [
            ("127.0.0.1:8080", Some(("127.0.0.1", 8080))),
            ("localhost: +8080", Some(("localhost", 8080))),
            ("localhost:\t\x0b-0", Some(("localhost", 0))),
            ("localhost:", Some(("localhost", 0))),
            ("localhost:0065535", Some(("localhost", 65535))),
            ("[::1]:8080", Some(("::1", 8080))),
            ("[::1]:", Some(("::1", 0))),
            ("a:b:1", None),
            ("localhost:65536", None),
            ("localhost:99999999999999999999", None),
            ("localhost:-1", None),
            ("localhost:+", None),
            ("localhost: ", None),
            ("localhost:80x", None),
            ("localhost", None),
            ("[::1]8080", None),
            ("[::1", None),
        ] {
            assert_eq!(server_address(address), parsed, "{address}");
        }
    }

    #[test]
    fn php_names_are_php_and_a_version() {
        for name in [
            "php",
            "php8",
            "php8.5",
            "php85",
            "/usr/local/bin/php8.5",
            "bin/php",
            "PHP",
            "Php8.5",
        ] {
            assert!(is_php_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "phpunit",
            "php-cgi",
            "php8.5-fpm",
            "ripht",
            "",
            "/",
            "xphp",
            "phpize",
        ] {
            assert!(!is_php_name(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn usage_names_the_command_as_invoked() {
        assert_eq!(Invocation::Run(OsStr::new("ripht")).program(), "ripht run");
        assert_eq!(
            Invocation::Php(OsStr::new("/opt/bin/php8.5")).program(),
            "php8.5"
        );
        assert_eq!(Invocation::Php(OsStr::new("php8.5")).program(), "php");
    }

    #[test]
    fn an_invoked_path_with_a_directory_is_kept_unresolved() {
        let invoked = invoked_path(OsStr::new("bin/php")).expect("a path");
        assert_eq!(invoked, std::env::current_dir().unwrap().join("bin/php"));
        assert!(invoked_path(OsStr::new("ripht-no-such-command-on-path")).is_none());
    }
}
