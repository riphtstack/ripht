//! Parse and execute standard `php` CLI command lines from Rust.
//!
//! Use [`Command::parse`] (or [`Command::parse_ripht_run`] to also accept
//! Ripht's `--trace`, `--trace-exclude` and `--child-entry`) to interpret OS arguments the
//! same way the `php` binary does — preserving raw OS bytes in script paths,
//! inline code, and `$argv` entries.
//!
//! A typical CLI flow has three steps:
//! 1. Parse arguments with [`Command::parse`].
//! 2. Build the PHP startup configuration with [`CommandStartup::sapi_config`]
//!    and pass it to [`Engine::configure`].
//! 3. Turn [`Command::action`] into a [`PreparedCommand`] with
//!    [`CommandAction::prepare`], then run it via
//!    [`PreparedCommand::execute`], [`PreparedCommand::execute_to_stdout`], or
//!    [`PreparedCommand::execute_to_writer`].
//!
//! `php -h` ([`CommandAction::Help`]) and `php -S` ([`CommandAction::Serve`])
//! parse cleanly but are handled by the host rather than
//! [`CommandAction::prepare`]: print [`usage`] for `-h`, and start
//! `ripht::advanced::serve::DevelopmentServer` (with the `serve` feature) for `-S`.
//!
//! ```rust
//! use std::ffi::OsString;
//! use ripht::command::{Command, CommandAction};
//!
//! let args: Vec<OsString> = ["-d", "memory_limit=256M", "-r", "echo 1 + 1;"]
//!     .into_iter()
//!     .map(OsString::from)
//!     .collect();
//! let parsed = Command::parse(&args)?;
//!
//! assert_eq!(parsed.startup.directives, [OsString::from("memory_limit=256M")]);
//! assert!(matches!(
//!     parsed.action,
//!     CommandAction::Inline { ref code, .. } if code == "echo 1 + 1;"
//! ));
//! # Ok::<(), ripht::command::CommandParseError>(())
//! ```

mod getopt;
#[doc(hidden)]
pub mod php;
pub(crate) mod stdout;

use std::borrow::Cow;
use std::cell::RefCell;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

pub use getopt::{OptionError, OptionErrorKind};

use crate::Engine;
use crate::advanced::execution::SinkResult;
use crate::execution::{
    CliCommand, CliLineAction, CliRequest, CliRequestError, ExecutionContext, ExecutionError,
    ExecutionResult, TracePatterns,
};

/// A parsed `php` CLI invocation (excluding the executable name in `argv[0]`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// The PHP action to perform and the arguments passed to the PHP program.
    pub action: CommandAction,
    /// Engine startup settings (`-c`, `-n`, `-d`, `-e`, `-a`, `--trace`, and
    /// `--child-entry`) evaluated before PHP initializes.
    pub startup: CommandStartup,
    /// A script path that `php` checks for existence before running an action
    /// that does not execute it (such as `-f FILE -r CODE`, `--ini FILE`, or
    /// `--rf NAME FILE`).
    pub checked_script: Option<OsString>,
}

impl Command {
    /// Parses OS arguments following a `php`-compatible executable name.
    ///
    /// Matches `php`'s own option scanning (`-r`, `-f`, `-d`, `-c`, `-n`, `-l`,
    /// `-B`/`-R`/`-F`/`-E`, `-S`/`-t`, `-s`, `-w`, `-a`, `-i`, `-m`, `-v`,
    /// `-h`, `--ini`, `--rf`/`--rc`/`--re`/`--rz`/`--ri`, bundled short flags,
    /// and `--` argument termination).
    ///
    /// # Errors
    ///
    /// Returns [`CommandParseError`] on unknown options, missing operands,
    /// conflicting modes (such as `-r` together with `-F`), or options
    /// recognized by `php` that this API does not run.
    pub fn parse(args: &[OsString]) -> Result<Self, CommandParseError> {
        Self::parse_options(args, false)
    }

    /// Parses a `php` command line while also accepting Ripht's own options:
    /// `--trace PATTERN`, `--trace-exclude PATTERN`, and
    /// `--child-entry CLASS::METHOD`.
    ///
    /// They must appear before the PHP script or `-r` code; once the PHP
    /// program starts, any later ones remain part of `$argv`.
    ///
    /// # Errors
    ///
    /// Returns [`CommandParseError`] on invalid PHP options, missing or non-UTF-8
    /// trace patterns, `--trace-exclude` without any `--trace`, trace flags
    /// attached to a non-executing action such as `-v` or `-i`, or
    /// `--child-entry` without a value.
    pub fn parse_ripht_run(args: &[OsString]) -> Result<Self, CommandParseError> {
        Self::parse_options(args, true)
    }

    /// php-cli's own reading of its arguments (`sapi/cli/php_cli.c` `main` and
    /// `do_cli`): the first `-h`, `-?`, `-i`, `-v`, `-m`, or invalid option ends
    /// the scan; modes and their conflicts follow `do_cli`; options end at the
    /// first non-option, a lone `-`, or `--`.
    fn parse_options(args: &[OsString], ripht_options: bool) -> Result<Self, CommandParseError> {
        if has_server_flag(args, ripht_options) {
            return Self::parse_server(args, ripht_options);
        }
        let mut startup = CommandStartup::default();
        let mut scan = getopt::Getopt::new(args);
        let mut mode = Mode::Standard;
        let mut script_file = None;
        let mut exec_direct = None;
        let mut exec_begin = None;
        let mut exec_run = None;
        let mut exec_end = None;
        let mut hide_argv = false;
        let mut interactive = false;
        let mut param_error = None;
        let mut unsupported = None;

        loop {
            if ripht_options
                && let Some(token) = scan.peek()
                && (is_trace_option(token) || is_child_entry_option(token))
            {
                // After the PHP program, Ripht's options are its arguments.
                if mode == Mode::CliDirect || (mode == Mode::Standard && script_file.is_some()) {
                    break;
                }
                if let Some(entry) = take_child_entry(&mut scan)? {
                    startup.child_entry = Some(entry);
                    continue;
                }
                if mode != Mode::Standard {
                    return Err(CommandParseError::UnsupportedTraceAction);
                }
                let mut index = scan.optind() - 1;
                let start = index;
                parse_trace_option(args, &mut index, &mut startup.trace)?;
                scan.skip(index - start + 1);
                continue;
            }

            let (code, operand) = match scan.next() {
                getopt::Scanned::End => break,
                getopt::Scanned::Invalid(error) => return Err(CommandParseError::Option(error)),
                getopt::Scanned::Option { code, operand } => (code, operand),
            };
            match code {
                b'c' => startup.ini = IniSelection::Path(operand.unwrap_or_default()),
                b'n' => {
                    if !matches!(startup.ini, IniSelection::Path(_)) {
                        startup.ini = IniSelection::Ignore;
                    }
                }
                b'd' => startup.directives.push(operand.unwrap_or_default()),
                b'h' | b'?' => return finish(CommandAction::Help, startup),
                b'i' => return finish(CommandAction::Info, startup),
                b'v' => return finish(CommandAction::Version, startup),
                b'm' => return finish(CommandAction::Modules, startup),
                // php reads -t only with -S.
                b'C' | b'q' | b't' => {}
                b'e' => startup.extended_info = true,
                b'a' => {
                    if !interactive {
                        if mode != Mode::Standard {
                            param_error = Some(PARAM_MODE_CONFLICT);
                            continue;
                        }
                        interactive = true;
                    }
                }
                b'H' => hide_argv = true,
                b'F' | b'R' => {
                    if mode == Mode::ProcessStdin {
                        if exec_run.is_some() || script_file.is_some() {
                            param_error = Some("You can use -R or -F only once.");
                            continue;
                        }
                    } else if mode != Mode::Standard {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    mode = Mode::ProcessStdin;
                    if code == b'F' {
                        script_file = operand;
                    } else {
                        exec_run = operand;
                    }
                }
                b'B' | b'E' => {
                    let slot = if code == b'B' {
                        &mut exec_begin
                    } else {
                        &mut exec_end
                    };
                    if mode == Mode::ProcessStdin {
                        if slot.is_some() {
                            param_error = Some(if code == b'B' {
                                "You can use -B only once."
                            } else {
                                "You can use -E only once."
                            });
                            continue;
                        }
                    } else if mode != Mode::Standard || interactive {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    mode = Mode::ProcessStdin;
                    *slot = operand;
                }
                b's' | b'w' => {
                    if matches!(mode, Mode::CliDirect | Mode::ProcessStdin) {
                        param_error = Some(if code == b's' {
                            "Source highlighting only works for files."
                        } else {
                            "Source stripping only works for files."
                        });
                        continue;
                    }
                    mode = if code == b's' {
                        Mode::Highlight
                    } else {
                        Mode::Strip
                    };
                }
                b'f' => {
                    if matches!(mode, Mode::CliDirect | Mode::ProcessStdin) {
                        param_error = Some(PARAM_MODE_CONFLICT);
                    } else if script_file.is_some() {
                        param_error = Some("You can use -f only once.");
                    } else {
                        script_file = operand;
                    }
                }
                b'r' => {
                    if mode == Mode::CliDirect {
                        if exec_direct.is_some() || script_file.is_some() {
                            param_error = Some("You can use -r only once.");
                            continue;
                        }
                    } else if mode != Mode::Standard || interactive {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    mode = Mode::CliDirect;
                    exec_direct = operand;
                }
                b'l' => {
                    if mode == Mode::Standard {
                        mode = Mode::Lint;
                    }
                }
                getopt::RFUNCTION => mode = reflection(ReflectionTarget::Function, operand),
                getopt::RCLASS => mode = reflection(ReflectionTarget::Class, operand),
                getopt::REXTENSION => mode = reflection(ReflectionTarget::Extension, operand),
                getopt::RZENDEXTENSION => {
                    mode = reflection(ReflectionTarget::ZendExtension, operand)
                }
                getopt::REXTINFO => mode = reflection(ReflectionTarget::ExtensionInfo, operand),
                getopt::INI => match operand {
                    None => mode = Mode::Ini { diff: false },
                    Some(value) if value == "diff" => mode = Mode::Ini { diff: true },
                    Some(_) => param_error = Some("Unknown argument for --ini"),
                },
                // Without a trace option before it, -S has gone to `parse_server`.
                b'S' => return Err(CommandParseError::UnsupportedTraceAction),
                // php's main() still acts on a later -h, -v, -i, -m, or invalid
                // option, so the refusal waits for the scan to end.
                code => {
                    unsupported.get_or_insert(code);
                }
            }
        }

        if let Some(message) = param_error {
            return Err(CommandParseError::Parameter(message));
        }
        if let Some(code) = unsupported {
            return Err(CommandParseError::UnsupportedOption {
                option: OsString::from(option_label(code)),
            });
        }

        let optind = scan.optind();
        let mut remaining = args.get(optind - 1..).unwrap_or_default();
        let follows_separator = optind >= 2 && args[optind - 2] == "--";
        if script_file.is_none()
            && !matches!(mode, Mode::CliDirect | Mode::ProcessStdin)
            && !follows_separator
            && let Some((script, rest)) = remaining.split_first()
        {
            script_file = Some(script.clone());
            remaining = rest;
        }
        let arguments = remaining.to_vec();

        // php's -H clears its copy of the arguments once the request starts,
        // and the operands it reads after that point into the cleared copy.
        if hide_argv {
            for code in [
                &mut exec_direct,
                &mut exec_begin,
                &mut exec_run,
                &mut exec_end,
            ]
            .into_iter()
            .flatten()
            {
                code.clear();
            }
            if let Mode::Reflection { name, .. } = &mut mode {
                name.clear();
            }
        }

        startup.interactive = interactive;
        let mut checked_script = None;
        let action = match mode {
            // php names the script, opens it and runs the shell instead.
            Mode::Standard if interactive => {
                checked_script = script_file.clone();
                CommandAction::Interactive {
                    script: script_file,
                    arguments,
                }
            }
            Mode::Standard => match script_file {
                Some(path) => CommandAction::Script { path, arguments },
                None => CommandAction::Stdin { arguments },
            },
            Mode::CliDirect => {
                checked_script = script_file;
                CommandAction::Inline {
                    code: exec_direct.unwrap_or_default(),
                    arguments,
                }
            }
            // php lints the first script, then each argument up to a `--`, each
            // in a request of its own.
            Mode::Lint => CommandAction::Lint {
                paths: script_file
                    .into_iter()
                    .chain(
                        arguments
                            .into_iter()
                            .take_while(|argument| argument != "--"),
                    )
                    .collect(),
            },
            Mode::Ini { diff } => {
                checked_script = script_file;
                CommandAction::Ini { diff }
            }
            Mode::ProcessStdin => {
                let each = match (exec_run, &script_file) {
                    (Some(code), _) => Some(LineAction::Code(code)),
                    // php reopens the script for each line from the cleared copy.
                    (None, Some(_)) if hide_argv => Some(LineAction::Script(OsString::new())),
                    (None, Some(path)) => Some(LineAction::Script(path.clone())),
                    (None, None) => None,
                };
                checked_script = script_file;
                CommandAction::LineLoop {
                    begin: exec_begin,
                    each,
                    end: exec_end,
                    arguments,
                }
            }
            Mode::Strip => {
                checked_script = script_file.clone();
                CommandAction::Strip { path: script_file }
            }
            Mode::Highlight => {
                checked_script = script_file.clone();
                CommandAction::Highlight { path: script_file }
            }
            Mode::Reflection { target, name } => {
                checked_script = script_file;
                CommandAction::Reflection { target, name }
            }
        };
        let mut command = finish(action, startup)?;
        command.checked_script = checked_script;
        Ok(command)
    }
}

impl Command {
    /// php's development server (`do_cli_server`): `-S` names the address,
    /// `-t` the document root, `-q` quiets it, and the first operand is the
    /// router; `-c`, `-n` and `-d` configure the engine, and php-cli's other
    /// options are ignored. The first of `-h`, `-i`, `-m`, `-v` and an invalid
    /// option wins, as php's `main` reads them before it starts the server.
    fn parse_server(args: &[OsString], ripht_options: bool) -> Result<Self, CommandParseError> {
        let mut startup = CommandStartup::default();
        let mut scan = getopt::Getopt::new(args);
        let mut address = OsString::new();
        let mut document_root = None;
        let mut quiet = false;
        loop {
            if ripht_options {
                if scan.peek().is_some_and(|token| is_trace_option(token)) {
                    return Err(CommandParseError::UnsupportedTraceAction);
                }
                if let Some(entry) = take_child_entry(&mut scan)? {
                    startup.child_entry = Some(entry);
                    continue;
                }
            }
            let (code, operand) = match scan.next() {
                getopt::Scanned::End => break,
                getopt::Scanned::Invalid(error) => return Err(CommandParseError::Option(error)),
                getopt::Scanned::Option { code, operand } => (code, operand),
            };
            match code {
                b'S' => address = operand.unwrap_or_default(),
                b't' => document_root = operand,
                b'q' => quiet = true,
                b'c' => startup.ini = IniSelection::Path(operand.unwrap_or_default()),
                b'n' => {
                    if !matches!(startup.ini, IniSelection::Path(_)) {
                        startup.ini = IniSelection::Ignore;
                    }
                }
                b'd' => startup.directives.push(operand.unwrap_or_default()),
                b'e' => startup.extended_info = true,
                b'h' | b'?' => return finish(CommandAction::Help, startup),
                b'i' => return finish(CommandAction::Info, startup),
                b'v' => return finish(CommandAction::Version, startup),
                b'm' => return finish(CommandAction::Modules, startup),
                _ => {}
            }
        }
        let router_script = args.get(scan.optind() - 1).cloned();
        finish(
            CommandAction::Serve {
                address,
                document_root,
                router_script,
                quiet,
            },
            startup,
        )
    }
}

/// Whether php's `main` would start the development server: an `-S` among
/// the options.
fn has_server_flag(args: &[OsString], ripht_options: bool) -> bool {
    let mut scan = getopt::Getopt::new(args);
    let mut names_program = false;
    loop {
        if ripht_options && !names_program && matches!(take_child_entry(&mut scan), Ok(Some(_))) {
            continue;
        }
        match scan.next() {
            getopt::Scanned::Option { code: b'S', .. } => return true,
            getopt::Scanned::Option { code, .. } => {
                names_program |= matches!(code, b'f' | b'r');
            }
            getopt::Scanned::End | getopt::Scanned::Invalid(_) => return false,
        }
    }
}

/// php's `param_mode_conflict` (`sapi/cli/php_cli.c`).
const PARAM_MODE_CONFLICT: &str = "Either execute direct code, process stdin or use a file.";

/// `do_cli`'s `context.mode`, as far as Ripht runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Standard,
    CliDirect,
    ProcessStdin,
    Strip,
    Highlight,
    Lint,
    Ini {
        diff: bool,
    },
    Reflection {
        target: ReflectionTarget,
        name: OsString,
    },
}

fn reflection(target: ReflectionTarget, name: Option<OsString>) -> Mode {
    Mode::Reflection {
        target,
        name: name.unwrap_or_default(),
    }
}

fn is_trace_option(token: &OsStr) -> bool {
    let bytes = token.as_encoded_bytes();
    bytes == b"--trace"
        || bytes.starts_with(b"--trace=")
        || bytes == b"--trace-exclude"
        || bytes.starts_with(b"--trace-exclude=")
}

const CHILD_ENTRY: &str = "--child-entry";

fn is_child_entry_option(token: &OsStr) -> bool {
    token
        .as_encoded_bytes()
        .strip_prefix(CHILD_ENTRY.as_bytes())
        .is_some_and(|rest| rest.is_empty() || rest[0] == b'=')
}

/// The value of `--child-entry` when `scan` reads that option next.
fn take_child_entry(scan: &mut getopt::Getopt<'_>) -> Result<Option<OsString>, CommandParseError> {
    let Some(token) = scan.peek().filter(|token| is_child_entry_option(token)) else {
        return Ok(None);
    };
    scan.skip(1);
    if token != CHILD_ENTRY {
        return Ok(Some(getopt::attached(token, CHILD_ENTRY.len() + 1)));
    }
    let entry = scan.peek().ok_or(CommandParseError::MissingOperand {
        option: CHILD_ENTRY,
    })?;
    scan.skip(1);
    Ok(Some(entry.clone()))
}

/// The option as php's usage writes it, for an option Ripht does not run.
fn option_label(code: u8) -> String {
    match code {
        getopt::REPEAT => "--repeat".to_string(),
        code => format!("-{}", char::from(code)),
    }
}

/// Refuses trace selection on an action that runs no PHP program.
fn finish(action: CommandAction, startup: CommandStartup) -> Result<Command, CommandParseError> {
    if startup.trace.is_some()
        && !matches!(
            &action,
            CommandAction::Script { .. }
                | CommandAction::Inline { .. }
                | CommandAction::Stdin { .. }
        )
    {
        return Err(CommandParseError::UnsupportedTraceAction);
    }

    if startup
        .trace
        .as_ref()
        .is_some_and(|trace| trace.include.is_empty())
    {
        return Err(CommandParseError::TraceRequiresInclude);
    }

    Ok(Command {
        action,
        startup,
        checked_script: None,
    })
}

/// The operation requested by a parsed `php` CLI command.
///
/// Convert executable actions into a [`PreparedCommand`] with
/// [`CommandAction::prepare`]. [`CommandAction::Help`] and
/// [`CommandAction::Serve`] are handled by the caller instead.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CommandAction {
    /// Execute a PHP script passed as a positional path or with `-f`.
    Script {
        /// Path to the script, preserving original OS bytes.
        path: OsString,
        /// Positional arguments passed to the PHP script in `$argv`.
        arguments: Vec<OsString>,
    },
    /// Execute inline PHP code passed with `-r` (without `<?php` tags).
    Inline {
        /// Inline PHP source, preserving original OS bytes.
        code: OsString,
        /// Arguments passed to the inline program in `$argv`.
        arguments: Vec<OsString>,
    },
    /// Read and execute PHP source from standard input.
    Stdin {
        /// Arguments passed to the standard-input program in `$argv`.
        arguments: Vec<OsString>,
    },
    /// Start PHP's built-in development server (`-S`).
    Serve {
        /// Listen address as supplied (`host:port` or `[host]:port`).
        address: OsString,
        /// Document root passed with `-t`, or `None` to use the working directory.
        document_root: Option<OsString>,
        /// Optional router script (first positional operand).
        router_script: Option<OsString>,
        /// Whether `-q` was passed to suppress request logging.
        quiet: bool,
    },
    /// Start PHP's interactive shell (`-a`).
    Interactive {
        /// Optional script path that `php-cli` records without executing.
        script: Option<OsString>,
        /// Arguments passed to the interactive session in `$argv`.
        arguments: Vec<OsString>,
    },
    /// Process standard input line by line (`-B`, `-R`, `-F`, `-E`).
    LineLoop {
        /// Code executed once before the first line (`-B`).
        begin: Option<OsString>,
        /// Code (`-R`) or script (`-F`) executed for every input line.
        each: Option<LineAction>,
        /// Code executed once after the last line (`-E`).
        end: Option<OsString>,
        /// Arguments passed to the PHP program in `$argv`.
        arguments: Vec<OsString>,
    },
    /// Print PHP source with comments and redundant whitespace removed (`-w`).
    Strip {
        /// Script to strip, or `None` to read from standard input.
        path: Option<OsString>,
    },
    /// Print syntax-highlighted HTML for PHP source (`-s`).
    Highlight {
        /// Script to highlight, or `None` to read from standard input.
        path: Option<OsString>,
    },
    /// Check PHP syntax without running the code (`-l`).
    Lint {
        /// Scripts to syntax-check in order; an empty list lints standard input.
        paths: Vec<OsString>,
    },
    /// Print `phpinfo()` output (`-i`).
    Info,
    /// Print compiled-in PHP and Zend modules (`-m`).
    Modules,
    /// Print loaded INI file paths (`--ini`) or non-default settings (`--ini=diff`).
    Ini {
        /// When `true`, show only INI directives that differ from built-in defaults.
        diff: bool,
    },
    /// Print `php` CLI usage help (`-h` or `-?`); format with [`usage`].
    Help,
    /// Print the linked PHP version banner (`-v`).
    Version,
    /// Print reflection output for a function, class, or extension (`--rf`, `--rc`, `--re`, `--rz`, `--ri`).
    Reflection {
        /// Which kind of PHP entity to inspect.
        target: ReflectionTarget,
        /// Entity name, preserving original OS bytes.
        name: OsString,
    },
}

/// Per-line body for a [`CommandAction::LineLoop`] (`-R` or `-F`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineAction {
    /// Inline PHP code (without `<?php` tags) executed for each line (`-R`).
    Code(OsString),
    /// PHP script path opened and executed for each line (`-F`).
    Script(OsString),
}

/// A parsed PHP command validated and ready to run on [`Engine`].
///
/// Created by [`CommandAction::prepare`]. Run it with [`execute`](Self::execute),
/// [`execute_streaming`](Self::execute_streaming),
/// [`execute_to_writer`](Self::execute_to_writer), or
/// [`execute_to_stdout`](Self::execute_to_stdout).
#[derive(Debug)]
#[non_exhaustive]
pub enum PreparedCommand {
    /// A script file prepared as an [`ExecutionContext`].
    Script(ExecutionContext),
    /// A native CLI command (inline `-r`, stdin, line loop, interactive shell,
    /// strip, highlight, stdin lint, `-i`, `-m`, `-v`, `--ini`, or reflection).
    Native(CliCommand),
    /// One or more script files to syntax-check (`-l`) sequentially.
    Lint(LintScripts),
}

/// One or more scripts prepared for `php -l` syntax checking.
///
/// Each script is linted in its own PHP request in order. If a script is
/// missing, linting stops at that script after reporting any earlier scripts;
/// if any script has a syntax error, the combined exit status is `255`.
#[derive(Debug)]
pub struct LintScripts {
    paths: Vec<OsString>,
}

impl LintScripts {
    /// Lints each script with `lint`, joining their output and messages. The
    /// exit status is 255 when any script fails, as php's is.
    fn run(
        self,
        mut lint: impl FnMut(CliCommand) -> Result<ExecutionResult, ExecutionError>,
    ) -> Result<ExecutionResult, ExecutionError> {
        let mut exit_status = 0;
        let mut body = Vec::new();
        let mut messages = Vec::new();
        for path in self.paths {
            let command = CliRequest::new()
                .without_ini_overrides()
                .build_lint(PathBuf::from(&path))
                .map_err(|_| ExecutionError::ScriptNotFound(PathBuf::from(path)))?;
            let result = lint(command)?;
            if result.exit_status() != 0 {
                exit_status = result.exit_status();
            }
            messages.extend(result.messages().cloned());
            body.append(&mut result.into_body());
        }
        Ok(ExecutionResult::new(
            200,
            exit_status,
            body,
            Vec::new(),
            messages,
        ))
    }
}

/// Error returned while preparing, running, or writing output for a PHP command.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandExecutionError {
    /// Building the underlying [`CliRequest`] for a script failed (for example,
    /// the script file does not exist).
    Request(CliRequestError),
    /// The PHP engine failed before producing a normal exit status.
    Execution(ExecutionError),
    /// On non-Unix platforms, an argument or inline code string was not valid UTF-8.
    InvalidOperand,
    /// The action (`Help` or `Serve`) is handled by the caller rather than
    /// [`CommandAction::prepare`].
    UnsupportedAction,
    /// Opening or flushing the output stream before execution failed.
    Output(io::Error),
    /// PHP ran, but writing an output chunk failed (for example, a broken pipe).
    ///
    /// PHP stopped the same way `php-cli` does when stdout fails, and `result`
    /// retains its exit status, diagnostic messages, and function trace.
    Delivery {
        /// The I/O error returned by the writer.
        error: io::Error,
        /// The execution result PHP produced before stopping.
        result: Box<ExecutionResult>,
    },
}

impl fmt::Display for CommandExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => write!(formatter, "{error}"),
            Self::Execution(error) => write!(formatter, "{error}"),
            Self::InvalidOperand => write!(formatter, "PHP argument is not UTF-8"),
            Self::UnsupportedAction => write!(formatter, "PHP command action is not executable"),
            Self::Output(error) => write!(formatter, "failed to open PHP output: {error}"),
            Self::Delivery { error, .. } => {
                write!(formatter, "failed to write PHP output: {error}")
            }
        }
    }
}

impl Error for CommandExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(error) => error.source(),
            Self::Execution(error) => error.source(),
            Self::Output(error) | Self::Delivery { error, .. } => error.source(),
            Self::InvalidOperand | Self::UnsupportedAction => None,
        }
    }
}

impl CommandAction {
    /// Prepares a parsed action for execution without starting PHP yet.
    ///
    /// Configure [`Engine`] with [`CommandStartup::sapi_config`] (and any
    /// signal or process handling your CLI needs) before running the returned
    /// [`PreparedCommand`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandExecutionError::Request`] if a script path is invalid,
    /// [`CommandExecutionError::InvalidOperand`] if a non-Unix argument is not
    /// valid UTF-8, or [`CommandExecutionError::UnsupportedAction`] for
    /// [`CommandAction::Help`] and [`CommandAction::Serve`].
    pub fn prepare(self) -> Result<PreparedCommand, CommandExecutionError> {
        // `CommandStartup::sapi_config` holds php-cli's settings, below `-d`.
        let request = CliRequest::new().without_ini_overrides();
        match self {
            Self::Script { path, arguments } => {
                let request = request.args(program_bytes(arguments)?);
                request
                    .build(PathBuf::from(path))
                    .map(PreparedCommand::Script)
                    .map_err(CommandExecutionError::Request)
            }
            Self::Inline { code, arguments } => {
                let request = request.args(program_bytes(arguments)?);
                Ok(PreparedCommand::Native(
                    request.build_inline(command_bytes(code)?),
                ))
            }
            Self::Stdin { arguments } => {
                let request = request.args(program_bytes(arguments)?);
                Ok(PreparedCommand::Native(request.build_stdin()))
            }
            Self::LineLoop {
                begin,
                each,
                end,
                arguments,
            } => {
                let request = request.args(program_bytes(arguments)?);
                let each = match each {
                    Some(LineAction::Code(code)) => Some(CliLineAction::Code(command_bytes(code)?)),
                    Some(LineAction::Script(path)) => {
                        Some(CliLineAction::Script(PathBuf::from(path)))
                    }
                    None => None,
                };
                Ok(PreparedCommand::Native(request.build_line_loop(
                    begin.map(command_bytes).transpose()?,
                    each,
                    end.map(command_bytes).transpose()?,
                )))
            }
            Self::Interactive { script, arguments } => {
                let request = request.args(program_bytes(arguments)?);
                let script = script.map(PathBuf::from);
                Ok(PreparedCommand::Native(
                    request.build_interactive(script.as_deref()),
                ))
            }
            Self::Strip { path: None } => Ok(PreparedCommand::Native(request.build_strip_stdin())),
            Self::Strip { path: Some(path) } => request
                .build_strip(PathBuf::from(path))
                .map(PreparedCommand::Native)
                .map_err(CommandExecutionError::Request),
            Self::Highlight { path: None } => {
                Ok(PreparedCommand::Native(request.build_highlight_stdin()))
            }
            Self::Highlight { path: Some(path) } => request
                .build_highlight(PathBuf::from(path))
                .map(PreparedCommand::Native)
                .map_err(CommandExecutionError::Request),
            Self::Lint { paths } if paths.is_empty() => {
                Ok(PreparedCommand::Native(request.build_lint_stdin()))
            }
            Self::Lint { paths } => Ok(PreparedCommand::Lint(LintScripts { paths })),
            Self::Info => Ok(PreparedCommand::Native(request.build_info())),
            Self::Modules => Ok(PreparedCommand::Native(request.build_modules())),
            Self::Reflection { target, name } => {
                let name = command_bytes(name)?;

                if target == ReflectionTarget::ExtensionInfo {
                    return Ok(PreparedCommand::Native(request.build_module_info(name)));
                }

                Ok(PreparedCommand::Native(
                    request.build_inline(reflection_source(target, &name)),
                ))
            }
            Self::Version => Ok(PreparedCommand::Native(request.build_version())),
            Self::Ini { diff: false } => Ok(PreparedCommand::Native(request.build_ini_config())),
            Self::Ini { diff: true } => Ok(PreparedCommand::Native(request.build_ini_diff())),
            // Help is text, printed by the caller with `usage`.
            Self::Help => Err(CommandExecutionError::UnsupportedAction),
            // The server is a host, started by the caller with `DevelopmentServer`.
            Self::Serve { .. } => Err(CommandExecutionError::UnsupportedAction),
        }
    }
}

impl PreparedCommand {
    /// Runs the command on the configured [`Engine`] and buffers all PHP output.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] if PHP cannot start or fails before
    /// producing an exit status.
    pub fn execute(self) -> Result<ExecutionResult, ExecutionError> {
        match self {
            Self::Script(context) => Engine::execute(context),
            Self::Native(command) => Engine::execute_cli(command),
            Self::Lint(scripts) => scripts.run(Engine::execute_cli),
        }
    }

    /// Runs the command on the configured [`Engine`], forwarding each output
    /// chunk to `on_output` as PHP writes it.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] if PHP cannot start or fails before
    /// producing an exit status.
    pub fn execute_streaming<F>(self, on_output: F) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        match self {
            Self::Script(context) => Engine::execute_streaming(context, on_output),
            Self::Native(command) => Engine::execute_cli_streaming(command, on_output),
            Self::Lint(scripts) => {
                let on_output = Rc::new(RefCell::new(on_output));
                scripts.run(|command| {
                    let on_output = Rc::clone(&on_output);
                    Engine::execute_cli_streaming(command, move |chunk| {
                        (on_output.borrow_mut())(chunk);
                    })
                })
            }
        }
    }

    /// Runs the command on [`Engine`] and writes each output chunk to `writer`.
    ///
    /// Each PHP output chunk is passed to a single [`Write::write_all`] call;
    /// `writer` is never flushed automatically, so buffering stays under the
    /// caller's control.
    ///
    /// If `writer` returns an error (such as `BrokenPipe`), PHP stops just as
    /// `php-cli` does when stdout fails: exit status `255`, unless the script
    /// called `ignore_user_abort(true)`, in which case it runs to completion
    /// while discarding further output.
    ///
    /// # Errors
    ///
    /// Returns [`CommandExecutionError::Execution`] on engine failure, or
    /// [`CommandExecutionError::Delivery`] carrying both the writer's I/O error
    /// and the completed [`ExecutionResult`].
    pub fn execute_to_writer<W: Write + 'static>(
        self,
        writer: W,
    ) -> Result<ExecutionResult, CommandExecutionError> {
        let output_error = Rc::new(RefCell::new(None));
        let writer = Rc::new(RefCell::new(writer));
        let output = || {
            let writer = Rc::clone(&writer);
            let output_error = Rc::clone(&output_error);
            move |chunk: &[u8]| match writer.borrow_mut().write_all(chunk) {
                Ok(()) => SinkResult::Continue,
                Err(error) => {
                    *output_error.borrow_mut() = Some(error);
                    SinkResult::Closed
                }
            }
        };
        let result = match self {
            Self::Script(context) => Engine::execute_streaming_fallible(context, output()),
            Self::Native(command) => Engine::execute_cli_streaming_fallible(command, output()),
            Self::Lint(scripts) => {
                scripts.run(|command| Engine::execute_cli_streaming_fallible(command, output()))
            }
        }
        .map_err(CommandExecutionError::Execution)?;

        if let Some(error) = output_error.borrow_mut().take() {
            return Err(CommandExecutionError::Delivery {
                error,
                result: Box::new(result),
            });
        }
        Ok(result)
    }

    /// Runs the command on [`Engine`] and writes every PHP output chunk
    /// directly to the process's standard output.
    ///
    /// Any bytes already buffered in Rust's `std::io::stdout()` are flushed
    /// before PHP starts. Each chunk reaches fd 1 in full before PHP resumes so
    /// PHP output stays ordered with child processes or native handles writing
    /// to standard output directly.
    ///
    /// On Linux and macOS, writes go straight to fd 1 without `std`'s line
    /// buffer; if fd 1 is non-blocking and full, writes wait for writability
    /// and fail with `TimedOut` only if 30 seconds pass without progress. On
    /// Windows, chunks flush through `std::io::stdout()`, waiting up to 2
    /// seconds when `native` is enabled for any pending stdout relay
    /// bytes to drain first.
    ///
    /// Write failures behave the same as in [`Self::execute_to_writer`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandExecutionError::Output`] if flushing stdout fails,
    /// [`CommandExecutionError::Execution`] on engine failure, or
    /// [`CommandExecutionError::Delivery`] if writing a chunk fails.
    pub fn execute_to_stdout(self) -> Result<ExecutionResult, CommandExecutionError> {
        let stdout = stdout::ChunkStdout::new().map_err(CommandExecutionError::Output)?;

        self.execute_to_writer(stdout)
    }

    /// [`Self::execute_to_stdout`], but waits for a reader as long as `php-cli`
    /// does: without a write timeout.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::execute_to_stdout`], except `TimedOut`.
    #[doc(hidden)]
    pub fn execute_to_stdout_without_timeout(
        self,
    ) -> Result<ExecutionResult, CommandExecutionError> {
        let stdout =
            stdout::ChunkStdout::without_timeout().map_err(CommandExecutionError::Output)?;

        self.execute_to_writer(stdout)
    }
}

/// Formats `php-cli`'s help text (`sapi/cli/php_cli.c` `php_cli_usage`,
/// PHP License 3.01) for the linked PHP version, using `program` as the
/// command name. Leaves out `--repeat`, which Ripht refuses.
#[must_use]
pub fn usage(program: &str) -> String {
    let options = if ripht_php_sapi::PHP_VERSION_ID < 80500 {
        USAGE_OPTIONS_8_4
    } else {
        USAGE_OPTIONS
    };
    format!(
        "Usage: {program} [options] [-f] <file> [--] [args...]\n   \
         {program} [options] -r <code> [--] [args...]\n   \
         {program} [options] [-B <begin_code>] -R <code> [-E <end_code>] [--] [args...]\n   \
         {program} [options] [-B <begin_code>] -F <file> [-E <end_code>] [--] [args...]\n   \
         {program} [options] -S <addr>:<port> [-t docroot] [router]\n   \
         {program} [options] -- [args...]\n   \
         {program} [options] -a\n\n{options}"
    )
}

const USAGE_OPTIONS: &str =
    "  -a               Run as interactive shell (requires readline extension)
  -c <path>|<file> Look for php.ini file in this directory
  -C               Do not chdir to the script's directory (no-op in CLI)
  -n               No configuration (ini) files will be used
  -d foo[=bar]     Define INI entry foo with value 'bar'
  -e               Generate extended information for debugger/profiler
  -f <file>        Parse and execute <file>.
  -h               This help
  -i               PHP information
  -l               Syntax check only (lint)
  -m               Show compiled in modules
  -q               Do not output HTTP headers (no-op in CLI)
  -r <code>        Run PHP <code> without using script tags <?..?>
  -B <begin_code>  Run PHP <begin_code> before processing input lines
  -R <code>        Run PHP <code> for every input line
  -F <file>        Parse and execute <file> for every input line
  -E <end_code>    Run PHP <end_code> after processing all input lines
  -H               Hide any passed arguments from external tools.
  -S <addr>:<port> Run with built-in web server.
  -t <docroot>     Specify document root <docroot> for built-in web server.
  -s               Output HTML syntax highlighted source.
  -v               Version number
  -w               Output source with stripped comments and whitespace.

  args...          Arguments passed to script. Use -- args when first argument
                   starts with - or script is read from stdin

  --ini            Show configuration file names
  --ini=diff       Show INI entries that differ from the built-in default

  --rf <name>      Show information about function <name>.
  --rc <name>      Show information about class <name>.
  --re <name>      Show information about extension <name>.
  --rz <name>      Show information about Zend extension <name>.
  --ri <name>      Show configuration for extension <name>.

";

/// php-cli 8.4's options: `-z`, and no `--ini=diff`.
const USAGE_OPTIONS_8_4: &str =
    "  -a               Run as interactive shell (requires readline extension)
  -c <path>|<file> Look for php.ini file in this directory
  -C               Do not chdir to the script's directory (no-op in CLI)
  -n               No configuration (ini) files will be used
  -d foo[=bar]     Define INI entry foo with value 'bar'
  -e               Generate extended information for debugger/profiler
  -f <file>        Parse and execute <file>.
  -h               This help
  -i               PHP information
  -l               Syntax check only (lint)
  -m               Show compiled in modules
  -q               Do not output HTTP headers (no-op in CLI)
  -r <code>        Run PHP <code> without using script tags <?..?>
  -B <begin_code>  Run PHP <begin_code> before processing input lines
  -R <code>        Run PHP <code> for every input line
  -F <file>        Parse and execute <file> for every input line
  -E <end_code>    Run PHP <end_code> after processing all input lines
  -H               Hide any passed arguments from external tools.
  -S <addr>:<port> Run with built-in web server.
  -t <docroot>     Specify document root <docroot> for built-in web server.
  -s               Output HTML syntax highlighted source.
  -v               Version number
  -w               Output source with stripped comments and whitespace.
  -z <file>        Load Zend extension <file>.

  args...          Arguments passed to script. Use -- args when first argument
                   starts with - or script is read from stdin

  --ini            Show configuration file names

  --rf <name>      Show information about function <name>.
  --rc <name>      Show information about class <name>.
  --re <name>      Show information about extension <name>.
  --rz <name>      Show information about Zend extension <name>.
  --ri <name>      Show configuration for extension <name>.

";

/// Converts an [`ExecutionResult`]'s PHP exit status into a POSIX one-byte
/// process exit code (`0..=255`).
#[must_use]
pub fn exit_code(result: &ExecutionResult) -> u8 {
    (result.exit_status() as u32 & 0xff) as u8
}

/// Runs PHP and returns its exit code when this process was started under the
/// name `php`.
///
/// Call it first in `main` and return the code it gives. A link to your program
/// named `php` (`php.exe` on Windows) then takes the arguments that `php` takes,
/// and `PHP_BINARY` is the path it was started by, so a tool that starts PHP
/// again stays on the PHP in your program. When it was started as plain `php`
/// and `PATH` has no such program, `PHP_BINARY` is your program's own path. A
/// name with a version, such as `php8.5`, counts too. Under any other name this
/// returns `None`.
///
/// Scripts run on plain PHP, without the functions, classes and settings your
/// program registers. `php -S` ends with exit code 1: the development server is
/// part of the `ripht` command.
///
/// # Examples
///
/// ```no_run
/// use std::process::ExitCode;
///
/// fn main() -> ExitCode {
///     if let Some(code) = ripht::command::run_if_named_php() {
///         return code;
///     }
///     println!("The program itself starts here.");
///     ExitCode::SUCCESS
/// }
/// ```
#[must_use = "return the exit code from `main`"]
pub fn run_if_named_php() -> Option<ExitCode> {
    let mut arguments = std::env::args_os();
    let argv0 = arguments.next().filter(|argv0| php::is_php_name(argv0))?;
    let code = php::run(&argv0, &arguments.collect::<Vec<_>>()).unwrap_or_else(|error| {
        php::report(error);
        ExitCode::FAILURE
    });
    Some(code)
}

fn program_bytes(arguments: Vec<OsString>) -> Result<Vec<Vec<u8>>, CommandExecutionError> {
    arguments.into_iter().map(command_bytes).collect()
}

fn reflection_source(target: ReflectionTarget, name: &[u8]) -> Vec<u8> {
    let method = target == ReflectionTarget::Function && name.windows(2).any(|pair| pair == b"::");
    let constructor: &[u8] = match target {
        ReflectionTarget::Function if method => b"ReflectionMethod",
        ReflectionTarget::Function => b"ReflectionFunction",
        ReflectionTarget::Class => b"ReflectionClass",
        ReflectionTarget::Extension => b"ReflectionExtension",
        ReflectionTarget::ZendExtension => b"ReflectionZendExtension",
        ReflectionTarget::ExtensionInfo => unreachable!("module info uses PHP's native printer"),
    };
    let mut source = Vec::with_capacity(256 + name.len() * 4);
    let hex = b"0123456789ABCDEF";

    source.extend_from_slice(br#"$name=""#);
    for byte in name {
        source.extend_from_slice(&[
            b'\\',
            b'x',
            hex[(byte >> 4) as usize],
            hex[(byte & 15) as usize],
        ]);
    }
    source.extend_from_slice(br#""; try { echo new "#);
    source.extend_from_slice(constructor);
    if method {
        source.extend_from_slice(br#"(...explode("::", $name, 2))"#);
    } else {
        source.extend_from_slice(br#"($name)"#);
    }
    source.extend_from_slice(br#", "\n"; } catch (Throwable $error) { echo "Exception: ", $error->getMessage(), "\n"; exit(1); }"#);

    source
}

#[cfg(unix)]
fn command_bytes(value: OsString) -> Result<Vec<u8>, CommandExecutionError> {
    use std::os::unix::ffi::OsStringExt;

    Ok(value.into_vec())
}

#[cfg(not(unix))]
fn command_bytes(value: OsString) -> Result<Vec<u8>, CommandExecutionError> {
    value
        .into_string()
        .map(String::into_bytes)
        .map_err(|_| CommandExecutionError::InvalidOperand)
}

/// The target of a PHP CLI reflection option.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReflectionTarget {
    /// A PHP function (`--rf`).
    Function,
    /// A PHP class (`--rc`).
    Class,
    /// A PHP extension (`--re`).
    Extension,
    /// A PHP extension's configuration (`--ri`).
    ExtensionInfo,
    /// A Zend extension (`--rz`).
    ZendExtension,
}

/// PHP startup options parsed from a CLI command before initializing [`Engine`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct CommandStartup {
    /// How PHP should locate `php.ini` (`-c`, `-n`, or default search).
    pub ini: IniSelection,
    /// Ordered `-d` INI directives (preserving duplicates and original OS bytes).
    pub directives: Vec<OsString>,
    /// Launch-time `--trace` / `--trace-exclude` patterns parsed by
    /// [`Command::parse_ripht_run`].
    pub trace: Option<CommandTracePatterns>,
    /// The `--child-entry` value parsed by [`Command::parse_ripht_run`], the
    /// method that `ripht_process_run` children call. The host checks it and
    /// passes it to `EngineProcess::child_boot` (feature `native`).
    pub child_entry: Option<OsString>,
    /// Whether `-e` was passed to emit extended debugger/profiler information.
    pub extended_info: bool,
    /// Whether `-a` was passed to run PHP's interactive shell.
    pub interactive: bool,
}

impl CommandStartup {
    /// Builds a [`SapiConfig`](ripht_php_sapi::SapiConfig) matching stock
    /// `php-cli` for these startup options, with `php_binary` exposed as
    /// `PHP_BINARY`.
    ///
    /// Configures the `cli` SAPI, enables CLI functions, keeps PHP's built-in
    /// `display_errors` / `log_errors` defaults below `php.ini`, ignores
    /// `php.ini` in the current working directory, sets a Unix `extension_dir`
    /// default of `lib/php/extensions` relative to the directory above the
    /// executable's directory (for example, `<prefix>/lib/php/extensions` for
    /// `<prefix>/bin/ripht`), and applies `-c` / `-n` and each `-d` entry in
    /// order. As `php-cli` does, PHP starts even if it cannot read the value of a
    /// `-d` entry, and ignores every one after it. It does not start if a name
    /// holds anything but ASCII letters, digits, `_`, `.` and `-`.
    ///
    /// # Errors
    ///
    /// Returns [`CommandConfigError`] if `php_binary`, `-c`, a `-d` entry, or
    /// the default `extension_dir` is not valid UTF-8, or if a `-d` entry has
    /// an empty directive name.
    pub fn sapi_config(
        &self,
        php_binary: &Path,
    ) -> Result<ripht_php_sapi::SapiConfig, CommandConfigError> {
        // php-cli's own settings (`HARDCODED_INI`), above php.ini and below `-d`.
        let mut base = ripht_php_sapi::SapiConfig::new()
            .ini_entry("implicit_flush", "1")
            .ini_entry("max_execution_time", "0")
            .ini_entry("max_input_time", "-1");
        if ripht_php_sapi::PHP_VERSION_ID < 80500 {
            base = base.ini_entry("register_argc_argv", "1");
        }

        self.sapi_config_from(base, php_binary)
    }

    /// Builds a CLI [`SapiConfig`](ripht_php_sapi::SapiConfig) like
    /// [`sapi_config`](Self::sapi_config), with `base`'s other settings kept and
    /// `-c` / `-n` and `-d` entries applied on top.
    ///
    /// `php-cli`'s defaults replace those in `base`: its
    /// [`ini_defaults`](ripht_php_sapi::SapiConfig::ini_defaults) and its
    /// `display_errors` and `log_errors` entries are dropped.
    ///
    /// # Errors
    ///
    /// Same as [`sapi_config`](Self::sapi_config).
    pub fn sapi_config_from(
        &self,
        base: ripht_php_sapi::SapiConfig,
        php_binary: &Path,
    ) -> Result<ripht_php_sapi::SapiConfig, CommandConfigError> {
        let executable = php_binary
            .to_str()
            .ok_or(CommandConfigError::NonUtf8Binary)?;
        // Stock php-cli leaves both error switches below php.ini: `display_errors`
        // on and `log_errors` off, so each diagnostic prints once, on stdout. The
        // SAPI's entries turn both on above php.ini, which would print every
        // diagnostic again on stderr and ignore the user's php.ini. Without them
        // PHP's own defaults apply, and php.ini, `-c`, `-n` and `-d` override them.
        let mut defaults = base;
        defaults
            .ini_entries
            .retain(|(key, _)| !matches!(key.as_str(), "display_errors" | "log_errors"));
        // php-cli keeps PHP's own defaults for these, below php.ini.
        defaults.ini_defaults.clear();
        if let Some(root) = executable_root() {
            defaults
                .ini_defaults
                .push(("extension_dir".to_string(), extension_dir(&root)?));
        }
        let mut config = defaults
            .sapi_name("cli")
            .pretty_name("Command Line Interface")
            .phpinfo_as_text(true)
            .ignore_cwd_ini(true)
            .ignore_ini_errors(true)
            .fastcgi_finish_request_compatibility(false)
            .cli_functions(true)
            .extended_info(self.extended_info)
            .executable_location(executable);

        match &self.ini {
            IniSelection::Default => {}
            IniSelection::Ignore => config = config.ignore_php_ini(true),
            IniSelection::Path(path) => {
                let path = path.to_str().ok_or(CommandConfigError::NonUtf8IniPath)?;
                config = config.ini_path(path);
            }
        }

        for directive in &self.directives {
            let directive = directive
                .to_str()
                .ok_or(CommandConfigError::NonUtf8Directive)?;
            let (key, value) = directive.split_once('=').unwrap_or((directive, "1"));
            if key.is_empty() {
                return Err(CommandConfigError::EmptyIniKey);
            }
            config = config.ini_entry(key, define_value(value));
        }

        Ok(config)
    }
}

/// `value` as `php -d` writes it into its INI text: in quotes unless it starts
/// with a letter, a digit or a quote, so that `/logs/a~1` is not an expression.
pub(crate) fn define_value(value: &str) -> Cow<'_, str> {
    match value.bytes().next() {
        Some(first) if !first.is_ascii_alphanumeric() && !matches!(first, b'"' | b'\'') => {
            Cow::Owned(format!("\"{value}\""))
        }
        _ => Cow::Borrowed(value),
    }
}

/// The directory above the `bin` directory of the resolved executable: a
/// release tarball's root.
#[cfg(unix)]
fn executable_root() -> Option<PathBuf> {
    let executable = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    Some(executable.parent()?.parent()?.to_path_buf())
}

#[cfg(not(unix))]
fn executable_root() -> Option<PathBuf> {
    None
}

/// The `extension_dir` default for a release tarball or PHP build rooted
/// at `root`: its `lib/php/extensions`. The compiled-in one names the build
/// machine's prefix. A canonical Windows root loses its `\\?\` prefix, which
/// PHP cannot open.
pub(crate) fn extension_dir(root: &Path) -> Result<String, CommandConfigError> {
    ripht_php_sapi::php_path(root)
        .join("lib")
        .join("php")
        .join("extensions")
        .into_os_string()
        .into_string()
        .map_err(|_| CommandConfigError::NonUtf8ExtensionDir)
}

/// Error returned by [`CommandStartup::sapi_config`] when a CLI startup option
/// cannot be passed to PHP.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CommandConfigError {
    /// The `php_binary` path (`PHP_BINARY`) is not valid UTF-8.
    NonUtf8Binary,
    /// The `-c` INI path is not valid UTF-8.
    NonUtf8IniPath,
    /// A `-d` directive is not valid UTF-8.
    NonUtf8Directive,
    /// A `-d` directive starts with `=` or is empty (no setting name).
    EmptyIniKey,
    /// The derived default `extension_dir` path is not valid UTF-8.
    NonUtf8ExtensionDir,
}

impl fmt::Display for CommandConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NonUtf8Binary => "PHP executable path is not UTF-8",
            Self::NonUtf8IniPath => "PHP ini path is not UTF-8",
            Self::NonUtf8Directive => "PHP ini directive is not UTF-8",
            Self::EmptyIniKey => "PHP ini key is empty",
            Self::NonUtf8ExtensionDir => "PHP extension directory path is not UTF-8",
        })
    }
}

impl Error for CommandConfigError {}

/// Function-tracing include and exclude patterns parsed by
/// [`Command::parse_ripht_run`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub struct CommandTracePatterns {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl CommandTracePatterns {
    /// Converts the parsed `--trace` and `--trace-exclude` flags into
    /// [`TracePatterns`] for the engine.
    #[must_use]
    pub fn into_patterns(self) -> TracePatterns {
        let patterns = self
            .include
            .into_iter()
            .fold(TracePatterns::new(), TracePatterns::include);

        self.exclude
            .into_iter()
            .fold(patterns, TracePatterns::exclude)
    }
}

/// How PHP locates `php.ini` files at startup (`-c`, `-n`, or default search).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum IniSelection {
    /// Use PHP's standard `php.ini` search rules.
    #[default]
    Default,
    /// Skip all `php.ini` files (`-n`) when no `-c` path was supplied.
    Ignore,
    /// Load configuration from the specified file or directory (`-c`), even if
    /// `-n` also appeared.
    Path(OsString),
}

/// Error returned when [`Command::parse`] or [`Command::parse_ripht_run`]
/// rejects a CLI argument list.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CommandParseError {
    /// An unknown option, missing option operand, or `-:`, matching the exact
    /// position `php` reports (and for which `php` prints usage and exits `1`).
    Option(OptionError),
    /// Conflicting or repeated PHP CLI modes (for example,
    /// `"You can use -f only once."`), matching `php`'s diagnostic text.
    Parameter(&'static str),
    /// One of Ripht's options was not followed by its value.
    MissingOperand {
        /// `"--trace"`, `"--trace-exclude"` or `"--child-entry"`.
        option: &'static str,
    },
    /// An option that stock `php` recognizes (such as `--repeat`), which this
    /// command runner does not support.
    UnsupportedOption {
        /// The unsupported option as formatted in `php`'s usage output.
        option: OsString,
    },
    /// A `--trace` or `--trace-exclude` pattern was not valid UTF-8.
    NonUtf8TracePattern,
    /// `--trace-exclude` was passed without any `--trace` include pattern.
    TraceRequiresInclude,
    /// `--trace` was passed alongside a non-executing action (such as `-v`, `-i`,
    /// or `-l`).
    UnsupportedTraceAction,
}

impl fmt::Display for CommandParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Option(error) => error.fmt(formatter),
            Self::Parameter(message) => formatter.write_str(message),
            Self::MissingOperand { option } => write!(formatter, "{option} requires an operand"),
            Self::UnsupportedOption { option } => {
                write!(
                    formatter,
                    "unsupported PHP option: {}",
                    option.to_string_lossy()
                )
            }
            Self::NonUtf8TracePattern => write!(formatter, "trace pattern is not UTF-8"),
            Self::TraceRequiresInclude => write!(formatter, "--trace requires an include pattern"),
            Self::UnsupportedTraceAction => {
                write!(formatter, "function tracing requires a PHP program")
            }
        }
    }
}

impl Error for CommandParseError {}

fn parse_trace_option(
    args: &[OsString],
    index: &mut usize,
    trace: &mut Option<CommandTracePatterns>,
) -> Result<(), CommandParseError> {
    let token = &args[*index];
    let bytes = token.as_encoded_bytes();
    let (option, pattern) = match bytes {
        b"--trace" | b"--trace-exclude" => {
            let option = if bytes == b"--trace" {
                "--trace"
            } else {
                "--trace-exclude"
            };
            *index += 1;
            let pattern = args
                .get(*index)
                .ok_or(CommandParseError::MissingOperand { option })?;

            if pattern.as_encoded_bytes().starts_with(b"-") {
                return Err(CommandParseError::MissingOperand { option });
            }

            (option, pattern.clone())
        }
        _ if bytes.starts_with(b"--trace=") => ("--trace", getopt::attached(token, 8)),
        _ if bytes.starts_with(b"--trace-exclude=") => {
            ("--trace-exclude", getopt::attached(token, 16))
        }
        _ => unreachable!("the caller saw a trace option"),
    };

    let pattern = pattern
        .to_str()
        .ok_or(CommandParseError::NonUtf8TracePattern)?;
    if pattern.is_empty() {
        return Err(CommandParseError::MissingOperand { option });
    }

    let trace = trace.get_or_insert_with(|| CommandTracePatterns {
        include: Vec::new(),
        exclude: Vec::new(),
    });
    if option == "--trace" {
        trace.include.push(pattern.to_owned());
    } else {
        trace.exclude.push(pattern.to_owned());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_extension_dir_is_lib_php_extensions_under_the_root() {
        assert_eq!(
            extension_dir(Path::new("/opt/ripht")),
            Ok("/opt/ripht/lib/php/extensions".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_extension_dir_is_lib_php_extensions_under_a_plain_windows_root() {
        for (root, expected) in [
            (r"C:\ripht", r"C:\ripht\lib\php\extensions"),
            (r"\\?\C:\ripht", r"C:\ripht\lib\php\extensions"),
            (r"\\?\UNC\files\ripht", r"\\files\ripht\lib\php\extensions"),
        ] {
            assert_eq!(
                extension_dir(Path::new(root)),
                Ok(expected.to_string()),
                "{root}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_root_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;

        let refused = extension_dir(Path::new(OsStr::from_bytes(b"/opt/\xff")));

        assert_eq!(refused, Err(CommandConfigError::NonUtf8ExtensionDir));
        assert_eq!(
            CommandConfigError::NonUtf8ExtensionDir.to_string(),
            "PHP extension directory path is not UTF-8"
        );
    }

    #[cfg(unix)]
    #[test]
    fn php_cli_takes_the_extension_dir_beside_the_executables_bin() {
        let executable = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let root = executable.parent().unwrap().parent().unwrap();
        let config = CommandStartup::default()
            .sapi_config(Path::new("/usr/bin/php"))
            .expect("configuration");

        assert_eq!(
            config.ini_defaults,
            [("extension_dir".to_string(), extension_dir(root).unwrap())]
        );
    }
}
