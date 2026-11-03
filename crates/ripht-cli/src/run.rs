//! PHP-compatible execution through the Ripht facade.

use std::error::Error;
use std::ffi::{OsStr, OsString};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use ripht::Engine;
use ripht::advanced::app::{ComposerManifestMatch, locate_composer_from, parse_composer};
use ripht::advanced::execution::SapiConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ripht::advanced::extension::SignalStop;
use ripht::advanced::extension::{EngineProcess, FingerprintSecret, ForkBoot};
use ripht::command::{
    self, Command, CommandAction, CommandExecutionError, CommandParseError, CommandStartup,
    IniSelection,
};
use ripht::execution::{CliRequestError, ExecutionError, FunctionTrace};

const MAX_DISPLAY_NODES: usize = 200;
const MAX_DISPLAY_DEPTH: u32 = 32;

/// `ripht run` takes php-cli's arguments as `php` does, so `main` hands them
/// over raw; this definition gives `ripht help run` its text.
#[derive(Debug, Args)]
#[command(
    disable_help_flag = true,
    after_help = "Trace one command: place repeatable --trace PATTERN and --trace-exclude PATTERN before the PHP action. Example: ripht run --trace='App\\*' script.php"
)]
pub(super) struct RunArgs {
    /// PHP options, a script, and its arguments.
    #[arg(value_name = "PHP_ARG", num_args = 0.., allow_hyphen_values = true, trailing_var_arg = true)]
    arguments: Vec<OsString>,
}

pub(super) fn execute(
    args: RunArgs,
    config_file: Option<&Path>,
    process: &EngineProcess,
) -> Result<ExitCode, Box<dyn Error>> {
    if config_file.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ripht run accepts PHP -c for php.ini; Ripht --config applies to application commands",
        )
        .into());
    }
    let argv0 = std::env::args_os().next().unwrap_or_default();
    execute_arguments(&args.arguments, Invocation::Run(&argv0), process)
}

/// How php-cli's arguments reached `ripht`.
#[derive(Clone, Copy, Debug)]
pub(super) enum Invocation<'a> {
    /// `ripht run ARGS`; `argv0` as invoked.
    Run(&'a OsStr),
    /// `ripht` under a php name (see [`named_php`]); `argv0` as invoked.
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
    fn php_binary(self) -> io::Result<PathBuf> {
        let executable = std::env::current_exe()?;
        Ok(match self {
            Self::Php(argv0) => invoked_path(argv0).unwrap_or(executable),
            Self::Run(argv0) => sibling_php(argv0, &executable).unwrap_or(executable),
        })
    }
}

/// Whether `argv0` names php: `php`, or `php` and a version such as `php8.5`
/// or `php85`, in any case, since case-insensitive file systems run `PHP` as
/// `php`. `phpunit` and `php-cgi` are not.
pub(super) fn named_php(argv0: &OsStr) -> bool {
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
        .find(|candidate| runs(candidate))
        .and_then(|candidate| std::path::absolute(candidate).ok())
}

/// Whether `path` is a file this process can run, as php's `X_OK` check asks.
fn runs(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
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

/// `php -l a.php b.php`: php lints each script in a request of its own, says
/// so for one it cannot open and goes on, and exits with the last failure it
/// recorded: 255 for a script with errors, 1 for a missing one.
fn lint_each(
    paths: Vec<OsString>,
    working_dir: &Path,
) -> Result<ripht::execution::ExecutionResult, CommandExecutionError> {
    let mut exit_status = 0;
    for path in paths {
        let lint = CommandAction::Lint {
            paths: vec![path.clone()],
        };
        match lint
            .prepare(working_dir)
            .and_then(|prepared| prepared.execute_to_stdout())
        {
            Ok(result) => {
                if result.exit_status() != 0 {
                    exit_status = result.exit_status();
                }
            }
            Err(CommandExecutionError::Execution(ExecutionError::ScriptNotFound(_))) => {
                could_not_open(path.as_encoded_bytes());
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

/// php-cli's message for a script it cannot open (`cli_seek_file_begin`), the
/// name written as given.
fn could_not_open(name: &[u8]) -> ExitCode {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(b"Could not open input file: ");
    let _ = stderr.write_all(name);
    let _ = stderr.write_all(b"\n");
    ExitCode::from(1)
}

/// Runs php-cli's `arguments`, as `php` would: its usage for `-h`, its own
/// messages for refused options, and the program's exit status otherwise.
pub(super) fn execute_arguments(
    arguments: &[OsString],
    invocation: Invocation<'_>,
    process: &EngineProcess,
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
    // Ripht's trace options belong to `ripht run`; php does not know them.
    let parsed = match invocation {
        Invocation::Run(_) => Command::parse_with_trace(arguments),
        Invocation::Php(_) => Command::parse(arguments),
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
    let trace = startup.trace.take();
    let trace_enabled = trace.is_some();
    let interactive = startup.interactive;
    let startup = configure(startup, trace_enabled, invocation.php_binary()?)?;
    // php-cli takes the argument area for its process title once it has read
    // its arguments. Refused while another thread runs, and then
    // `cli_set_process_title()` warns, as on a platform without a title.
    // SAFETY: `ripht` read its arguments in `dispatch` and reads none after.
    let _ = unsafe { process.capture_process_title() };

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

    let working_dir = std::env::current_dir()?;
    let script = match &action {
        CommandAction::Script { path, .. } => Some(working_dir.join(path)),
        _ => None,
    };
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
        CommandAction::Lint { paths } if !paths.is_empty() => lint_each(paths, &working_dir),
        action => {
            let named = match &action {
                CommandAction::Script { path, .. } => path.clone(),
                _ => OsString::new(),
            };
            let prepared = match action.prepare(&working_dir) {
                Ok(prepared) => prepared,
                Err(CommandExecutionError::Request(CliRequestError::ScriptNotFound(_))) => {
                    return Ok(could_not_open(named.as_encoded_bytes()));
                }
                Err(error) => return Err(error.into()),
            };

            // `prepare` has confirmed the script exists, so its directory does too.
            if let Some(script) = &script
                && let Some(boot) = script_fork_boot(script)
            {
                process.fork_boot(boot)?;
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

/// A run that ended after SIGINT or SIGTERM. `main` exits by the signal once its
/// engine process dropped.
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

/// The fork boot for a script: the autoload file of the Composer project that
/// holds it, found from the script's directory upward. A script outside any
/// Composer project has none, and so does one whose manifest cannot be read or
/// parsed, or whose autoload file does not exist yet (`composer install` never
/// ran): the fork boot only matters to a script that forks, so none of these may
/// stop a script that never does, and a child is never handed a path that is
/// not there. Without a boot, `ripht_process_run` refuses `fork_boot_unavailable`.
fn script_fork_boot(script: &Path) -> Option<ForkBoot> {
    directory_fork_boot(script.parent()?)
}

/// The fork boot for PHP running in `directory`: the autoload file of the
/// Composer project that holds it, under the same rules as a script's.
pub(super) fn directory_fork_boot(directory: &Path) -> Option<ForkBoot> {
    let location = locate_composer_from(directory, ComposerManifestMatch::File).ok()??;
    let project = parse_composer(&location).ok()?;
    let autoload = project.vendor_directory().join("autoload.php");

    autoload.is_file().then(|| ForkBoot::autoload(autoload))
}

fn configure(
    startup: CommandStartup,
    trace_enabled: bool,
    php_binary: PathBuf,
) -> Result<SapiConfig, Box<dyn Error>> {
    let executable = php_binary.into_os_string().into_string().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "PHP executable path is not UTF-8",
        )
    })?;
    // Stock php-cli leaves both error switches below php.ini: `display_errors`
    // on and `log_errors` off, so each diagnostic prints once, on stdout. The
    // SAPI's entries turn both on above php.ini, which would print every
    // diagnostic again on stderr and ignore the user's php.ini. Without them
    // PHP's own defaults apply, and php.ini, `-c`, `-n` and `-d` override them.
    let mut defaults = SapiConfig::new();
    defaults
        .ini_entries
        .retain(|(key, _)| !matches!(key.as_str(), "display_errors" | "log_errors"));
    // php-cli keeps PHP's own defaults for these, below php.ini.
    defaults.ini_defaults.clear();
    let mut config = defaults
        .sapi_name("cli")
        .pretty_name("Command Line Interface")
        .function_tracing(trace_enabled)
        .phpinfo_as_text(true)
        .ignore_cwd_ini(true)
        .fastcgi_finish_request_compatibility(false)
        .cli_functions(true)
        .extended_info(startup.extended_info)
        .executable_location(executable);

    match startup.ini {
        IniSelection::Default => {}
        IniSelection::Ignore => config = config.ignore_php_ini(true),
        IniSelection::Path(path) => {
            let path = path.into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "PHP ini path is not UTF-8")
            })?;
            config = config.ini_path(path);
        }
    }

    for directive in startup.directives {
        let directive = directive.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "PHP ini directive is not UTF-8",
            )
        })?;
        let (key, value) = directive.split_once('=').unwrap_or((&directive, "1"));
        if key.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "PHP ini key is empty").into());
        }
        config = config.ini_entry(key, value);
    }

    Ok(config)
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
            assert!(named_php(OsStr::new(name)), "{name}");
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
            assert!(!named_php(OsStr::new(name)), "{name}");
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
