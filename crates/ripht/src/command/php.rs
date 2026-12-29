//! Running as `php`: the names it has, and what it prints when it runs no program.

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::{Command, CommandAction, CommandExecutionError, CommandParseError, exit_code, usage};
use crate::Engine;
use crate::execution::{CliRequestError, ExecutionError, ExecutionResult};

/// Runs `arguments` as php does and returns its exit status.
pub(super) fn run(argv0: &OsStr, arguments: &[OsString]) -> Result<ExitCode, Box<dyn Error>> {
    let usage = usage(&program_name(argv0));
    let command = match Command::parse(arguments) {
        Ok(command) => command,
        Err(error) => return Ok(refuse(error, &usage)?),
    };
    match command.action {
        CommandAction::Help => {
            let _ = show(usage);
            return Ok(ExitCode::SUCCESS);
        }
        CommandAction::Serve { .. } => {
            report("This program has no development server.");
            return Ok(ExitCode::FAILURE);
        }
        _ => {}
    }

    let php_binary = invoked_path(argv0).map_or_else(std::env::current_exe, Ok)?;
    let config = command.startup.sapi_config(&php_binary)?;
    // Below php.ini and `-d`, which may name another.
    #[cfg(windows)]
    let config = config.ini_default("opcache.cache_id", opcache_cache_id("", 0)?);
    Engine::configure(config)?;
    // Refused while another thread runs, and then `cli_set_process_title()` warns.
    let _ = crate::process_env::while_single_threaded(|| {
        // SAFETY: only this thread runs, or the platform serializes environment access
        // (Windows). The arguments are read already.
        unsafe { ripht_php_sapi::capture_process_title() }
    });
    Engine::start()?;

    if let Some(status) = stop_before_action(
        command.startup.interactive,
        command.checked_script.as_deref(),
    ) {
        return Ok(status);
    }
    let result = match command.action {
        CommandAction::Lint { paths } if !paths.is_empty() => lint_each(paths),
        action => match action.prepare() {
            Ok(prepared) => prepared.execute_to_stdout_without_timeout(),
            Err(CommandExecutionError::Request(CliRequestError::ScriptNotFound(path))) => {
                return Ok(could_not_open(path.as_os_str()));
            }
            Err(error) => Err(error),
        },
    };
    let result = match result {
        // php ends silently when nobody reads its output.
        Err(CommandExecutionError::Delivery { result, .. }) => *result,
        result => result?,
    };
    Ok(ExitCode::from(exit_code(&result)))
}

/// Reports whether `argv0` looks like a PHP executable name (`php`, `php8.5`,
/// `php85`, etc., case-insensitively and ignoring `.exe` on Windows).
///
/// Rejects tool names such as `phpunit`, `php-cgi`, `php8.5-fpm`, and `phpize`.
pub fn is_php_name(argv0: &OsStr) -> bool {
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
pub fn invoked_path(argv0: &OsStr) -> Option<PathBuf> {
    let invoked = Path::new(argv0);
    if invoked.components().count() > 1 {
        return std::path::absolute(invoked).ok();
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(invoked))
        .find(|candidate| is_executable(candidate))
        .and_then(|candidate| std::path::absolute(candidate).ok())
}

/// Whether `path` is a file somebody may run. On Windows, every file is.
pub fn is_executable(path: &Path) -> bool {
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

/// The name php's usage shows: the base name it was run as when that was a
/// path, and `php` otherwise.
pub fn program_name(argv0: &OsStr) -> String {
    let invoked = Path::new(argv0);
    if invoked.components().count() > 1 {
        invoked
            .file_name()
            .unwrap_or(argv0)
            .to_string_lossy()
            .into_owned()
    } else {
        "php".to_string()
    }
}

/// Prints why php refuses its arguments and returns its exit status. Gives back
/// an error that php does not have.
pub fn refuse(error: CommandParseError, usage: &str) -> Result<ExitCode, CommandParseError> {
    match error {
        CommandParseError::Option(error) => {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(&error.message());
            let _ = stderr.write_all(b"\n");
            let _ = show(usage);
            Ok(ExitCode::from(1))
        }
        CommandParseError::Parameter(message) => Ok(refuse_options(message)),
        error => Err(error),
    }
}

/// What php does between its start and its action: announce the interactive
/// shell and open `checked_script`. Returns its exit status when it ends there.
pub fn stop_before_action(interactive: bool, checked_script: Option<&OsStr>) -> Option<ExitCode> {
    // php refuses -a while parsing when readline installed no shell, and
    // announces the shell before it opens any script.
    if interactive {
        if !Engine::has_interactive_shell() {
            return Some(refuse_options(
                "Interactive shell (-a) requires the readline extension.",
            ));
        }
        if show("Interactive shell\n\n").is_err()
            && let Some(status) = UNREAD
        {
            return Some(ExitCode::from(status));
        }
    }
    checked_script
        .filter(|path| !can_open(path))
        .map(could_not_open)
}

/// Runs `php -l` across multiple files, executing each file in its own request,
/// reporting unreadable files to `stderr`, and returning the last failure code
/// (`255` for syntax errors, `1` for missing files).
pub fn lint_each(paths: Vec<OsString>) -> Result<ExecutionResult, CommandExecutionError> {
    let mut exit_status = 0;
    for path in paths {
        let lint = CommandAction::Lint {
            paths: vec![path.clone()],
        };
        match lint
            .prepare()
            .and_then(|prepared| prepared.execute_to_stdout_without_timeout())
        {
            Ok(result) => {
                if result.exit_status() != 0 {
                    exit_status = result.exit_status();
                }
            }
            Err(CommandExecutionError::Execution(ExecutionError::ScriptNotFound(_))) => {
                let _ = could_not_open(&path);
                exit_status = 1;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(ExecutionResult::new(
        200,
        exit_status,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ))
}

/// php's exit status when nobody reads a text it prints before it runs a script.
/// macOS keeps that text, so php's last flush fails too and php aborts; Linux drops
/// it, and php keeps the status it had.
const UNREAD: Option<u8> = if cfg!(target_os = "macos") {
    Some(255)
} else {
    None
};

/// Writes `text` to stdout.
pub fn show(text: impl Display) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    write!(stdout, "{text}")?;
    stdout.flush()
}

/// Prints why php refuses its options.
fn refuse_options(message: impl Display) -> ExitCode {
    let status = match show(format_args!("{message}\n")) {
        Ok(()) => 1,
        Err(_) => UNREAD.unwrap_or(1),
    };
    ExitCode::from(status)
}

/// Writes `line` to stderr. php goes on when nobody reads it.
pub fn report(line: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}

/// Prints PHP CLI's standard `"Could not open input file: <name>"` message to
/// `stderr` and returns exit code `1`.
pub fn could_not_open(name: &OsStr) -> ExitCode {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(b"Could not open input file: ");
    let _ = stderr.write_all(name.as_encoded_bytes());
    let _ = stderr.write_all(b"\n");
    ExitCode::from(1)
}

/// Whether PHP can open the script `path`. A pipe is not tried: its writer
/// would lose its reader.
fn can_open(path: &OsStr) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|file| !(file.is_file() || file.is_dir()) || std::fs::File::open(path).is_ok())
}

/// An `opcache.cache_id` for this executable within `server`, as of its
/// `roll`th roll.
///
/// Windows maps one OPcache segment per id, and a process whose executable
/// sits at another path dies attaching to another's: "Opcode handlers are
/// unusable due to ASLR". A segment lives until its last process ends, so the
/// workers a roll starts beside older ones need an id of their own.
#[cfg(windows)]
pub fn opcache_cache_id(server: &str, roll: u64) -> io::Result<String> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::hash::DefaultHasher::new();
    server.hash(&mut hasher);
    roll.hash(&mut hasher);
    std::env::current_exe()?.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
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
    fn usage_names_php_as_invoked() {
        assert_eq!(program_name(OsStr::new("/opt/bin/php8.5")), "php8.5");
        assert_eq!(program_name(OsStr::new("php8.5")), "php");
    }

    #[test]
    fn an_invoked_path_with_a_directory_is_kept_unresolved() {
        let invoked = invoked_path(OsStr::new("bin/php")).expect("a path");
        assert_eq!(invoked, std::env::current_dir().unwrap().join("bin/php"));
        assert!(invoked_path(OsStr::new("ripht-no-such-command-on-path")).is_none());
    }
}
