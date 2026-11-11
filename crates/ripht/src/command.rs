//! PHP CLI parsing and execution without application command policy.

mod getopt;
mod stdout;

use std::cell::RefCell;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub use getopt::{OptionError, OptionErrorKind};

use crate::Engine;
use crate::advanced::execution::{SinkResult, TracePatterns};
use crate::execution::{
    CliCommand, CliLineAction, CliRequest, CliRequestError, ExecutionContext, ExecutionError,
    ExecutionResult,
};

/// A parsed PHP CLI invocation, excluding the executable name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// The requested PHP operation and its program arguments.
    pub action: CommandAction,
    /// Configuration inputs evaluated before PHP engine startup.
    pub startup: CommandStartup,
    /// A script php opens before running an action that does not execute it
    /// (`-f FILE -r CODE`, `--ini FILE`, `--rf NAME FILE`): php refuses the
    /// command when it is missing.
    pub checked_script: Option<OsString>,
}

impl Command {
    /// Parse the OS arguments following a PHP-compatible executable name.
    pub fn parse(args: &[OsString]) -> Result<Self, CommandParseError> {
        Self::parse_options(args, false)
    }

    /// Parse a PHP command with Ripht's launch-time function trace options.
    ///
    /// Trace options must precede the PHP action. After a script or inline
    /// source, they remain PHP program arguments.
    pub fn parse_with_trace(args: &[OsString]) -> Result<Self, CommandParseError> {
        Self::parse_options(args, true)
    }

    /// php-cli's own reading of its arguments (`sapi/cli/php_cli.c` `main` and
    /// `do_cli`): the first `-h`, `-?`, `-i`, `-v`, `-m`, or invalid option ends
    /// the scan; modes and their conflicts follow `do_cli`; options end at the
    /// first non-option, a lone `-`, or `--`.
    fn parse_options(args: &[OsString], trace_options: bool) -> Result<Self, CommandParseError> {
        if names_server(args) {
            return Self::parse_server(args);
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
            if trace_options
                && let Some(token) = scan.peek()
                && is_trace_option(token)
            {
                match mode {
                    // After the PHP program, trace options are its arguments.
                    Mode::CliDirect => break,
                    Mode::Standard if script_file.is_some() => break,
                    Mode::Standard => {}
                    _ => return Err(CommandParseError::UnsupportedTraceAction),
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
                b'C' | b'q' => {}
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
    /// options are ignored. `-h` and an invalid option still win in order, as
    /// php's `main` reads them first.
    fn parse_server(args: &[OsString]) -> Result<Self, CommandParseError> {
        let mut startup = CommandStartup::default();
        let mut scan = getopt::Getopt::new(args);
        let mut address = OsString::new();
        let mut document_root = None;
        let mut quiet = false;
        loop {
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
                _ => {}
            }
        }
        let router = args.get(scan.optind() - 1).cloned();
        finish(
            CommandAction::Serve {
                address,
                document_root,
                router,
                quiet,
            },
            startup,
        )
    }
}

/// Whether php's `main` would start the development server: an `-S` among
/// the options.
fn names_server(args: &[OsString]) -> bool {
    let mut scan = getopt::Getopt::new(args);
    loop {
        match scan.next() {
            getopt::Scanned::Option { code: b'S', .. } => return true,
            getopt::Scanned::Option { .. } => {}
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

/// PHP's requested operation. Executing it is a separate capability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandAction {
    /// Execute a script supplied as a bare operand or with `-f`.
    Script {
        /// The script path, retaining the operating system's original bytes.
        path: OsString,
        /// Arguments passed to the PHP script.
        arguments: Vec<OsString>,
    },
    /// Execute source supplied with `-r`, without PHP opening tags.
    Inline {
        /// Inline source, retaining the original operating-system representation.
        code: OsString,
        /// Arguments passed to the inline PHP program.
        arguments: Vec<OsString>,
    },
    /// Read and execute PHP source from standard input.
    Stdin {
        /// Arguments passed to the standard-input PHP program.
        arguments: Vec<OsString>,
    },
    /// Run php's development server (`-S`).
    Serve {
        /// The address to listen on, as given (`host:port` or `[host]:port`).
        address: OsString,
        /// The document root (`-t`); the working directory when absent.
        document_root: Option<OsString>,
        /// The router script, the first operand.
        router: Option<OsString>,
        /// `-q`: no request log.
        quiet: bool,
    },
    /// Run PHP's interactive shell (`-a`).
    Interactive {
        /// The script php-cli names as the program and does not run.
        script: Option<OsString>,
        /// Arguments passed to the PHP program.
        arguments: Vec<OsString>,
    },
    /// Run code for each line of standard input (`-B`, `-R`, `-F`, `-E`).
    LineLoop {
        /// Code run before the first line (`-B`).
        begin: Option<OsString>,
        /// What runs for each line (`-R` or `-F`).
        each: Option<LineAction>,
        /// Code run after the last line (`-E`).
        end: Option<OsString>,
        /// Arguments passed to the PHP program.
        arguments: Vec<OsString>,
    },
    /// Print the source without comments and redundant whitespace (`-w`);
    /// standard input when no path is given.
    Strip {
        /// The script, retaining the operating system's original bytes.
        path: Option<OsString>,
    },
    /// Print the source as highlighted HTML (`-s`); standard input when no
    /// path is given.
    Highlight {
        /// The script, retaining the operating system's original bytes.
        path: Option<OsString>,
    },
    /// Check PHP syntax without executing a program.
    Lint {
        /// The scripts, each linted in its own request; none lints standard
        /// input.
        paths: Vec<OsString>,
    },
    /// Print PHP configuration and runtime information (`-i`).
    Info,
    /// Print loaded PHP and Zend modules (`-m`).
    Modules,
    /// Print selected INI configuration (`--ini` or `--ini=diff`).
    Ini {
        /// Show only settings different from PHP's built-in defaults.
        diff: bool,
    },
    /// Print PHP command help.
    Help,
    /// Print the PHP version.
    Version,
    /// Print information about a PHP function, class, or extension.
    Reflection {
        /// The PHP entity being inspected.
        target: ReflectionTarget,
        /// The requested name, retaining original operating-system bytes.
        name: OsString,
    },
}

/// What a [`CommandAction::LineLoop`] runs for each line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineAction {
    /// Code without PHP opening tags (`-R`).
    Code(OsString),
    /// A script, opened for each line (`-F`).
    Script(OsString),
}

/// A PHP command prepared for the configured engine.
#[derive(Debug)]
pub enum PreparedCommand {
    /// A named PHP script with its byte-preserving program arguments.
    Script(ExecutionContext),
    /// A native interpreter command such as inline source, stdin lint, or
    /// phpinfo.
    Native(CliCommand),
    /// Scripts to lint, each in a request of its own, in order.
    Lint(LintScripts),
}

/// `php -l a.php b.php`: each script is linted in a request of its own, and a
/// missing one stops the run there, after the scripts before it.
#[derive(Debug)]
pub struct LintScripts {
    working_dir: PathBuf,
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
                .with_working_dir(&self.working_dir)
                .build_lint(PathBuf::from(&path))
                .map_err(|_| ExecutionError::ScriptNotFound(PathBuf::from(path)))?;
            let mut result = lint(command)?;
            if result.exit_status() != 0 {
                exit_status = result.exit_status();
            }
            body.append(&mut result.take_body());
            messages.extend(result.all_messages().cloned());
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

/// Preparation, execution, or output failure for a PHP command.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandExecutionError {
    /// A named script could not become a CLI request.
    Request(CliRequestError),
    /// PHP execution failed before producing an ordinary exit status.
    Execution(ExecutionError),
    /// A non-Unix argument could not be represented as PHP bytes.
    InvalidOperand,
    /// The action is parsed but has no generic execution implementation.
    UnsupportedAction,
    /// The selected output writer could not be opened.
    Output(io::Error),
    /// PHP ran, and a write of its output failed. PHP stopped as php-cli does
    /// on a failed stdout write; `result` holds its exit status and trace.
    Delivery {
        /// The write failure.
        error: io::Error,
        /// The execution PHP completed.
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
            Self::Request(error) => Some(error),
            Self::Execution(error) => Some(error),
            Self::Output(error) | Self::Delivery { error, .. } => Some(error),
            Self::InvalidOperand | Self::UnsupportedAction => None,
        }
    }
}

impl CommandAction {
    /// Prepare a supported PHP action without starting a request.
    ///
    /// The caller configures [`Engine`] and any product-specific signal or
    /// process policy before executing the returned value.
    ///
    /// # Errors
    ///
    /// Returns a typed request or argument error, or `UnsupportedAction` for
    /// help, version, and INI actions that require host policy.
    pub fn prepare(self, working_dir: &Path) -> Result<PreparedCommand, CommandExecutionError> {
        let request = CliRequest::new().with_working_dir(working_dir);
        match self {
            Self::Script { path, arguments } => {
                let request = request.with_args(program_bytes(arguments)?);
                request
                    .build(PathBuf::from(path))
                    .map(PreparedCommand::Script)
                    .map_err(CommandExecutionError::Request)
            }
            Self::Inline { code, arguments } => {
                let request = request.with_args(program_bytes(arguments)?);
                Ok(PreparedCommand::Native(
                    request.build_inline(command_bytes(code)?),
                ))
            }
            Self::Stdin { arguments } => {
                let request = request.with_args(program_bytes(arguments)?);
                Ok(PreparedCommand::Native(request.build_stdin()))
            }
            Self::LineLoop {
                begin,
                each,
                end,
                arguments,
            } => {
                let request = request.with_args(program_bytes(arguments)?);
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
                let request = request.with_args(program_bytes(arguments)?);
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
            Self::Lint { paths } => Ok(PreparedCommand::Lint(LintScripts {
                working_dir: working_dir.to_path_buf(),
                paths,
            })),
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
    /// Execute through the configured engine and buffer PHP output.
    ///
    /// # Errors
    ///
    /// Returns the SAPI execution error before a PHP exit status exists.
    pub fn execute(self) -> Result<ExecutionResult, ExecutionError> {
        match self {
            Self::Script(context) => Engine::execute(context),
            Self::Native(command) => Engine::execute_cli(command),
            Self::Lint(scripts) => scripts.run(Engine::execute_cli),
        }
    }

    /// Execute through the configured engine and stream each output chunk.
    ///
    /// # Errors
    ///
    /// Returns the SAPI execution error before a PHP exit status exists.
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

    /// Execute and write PHP output to an owned writer.
    ///
    /// Each output chunk is passed to one `write_all` call on `writer`. The
    /// writer is never flushed: buffering, and when buffered bytes go out, are
    /// the writer's own.
    ///
    /// If the writer fails, PHP stops as php-cli does when stdout fails:
    /// exit status 255, unless the script called `ignore_user_abort(true)`,
    /// in which case it runs to its end with its output discarded.
    ///
    /// # Errors
    ///
    /// Returns a typed execution error, or
    /// [`CommandExecutionError::Delivery`] holding the write error and the
    /// completed execution.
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

    /// Execute and write PHP output to the process's standard output.
    ///
    /// Each output chunk is written in full to fd 1 before PHP continues, so a
    /// partial line is never held back behind a later writer on the same
    /// descriptor, such as a child process or a native writing the standard
    /// stream directly. Output already buffered in `std`'s `Stdout` is flushed
    /// first.
    ///
    /// On Linux and macOS the chunk bypasses `std`'s buffer and goes straight to
    /// fd 1. A non-blocking fd 1 that is full waits for writability and resumes
    /// from the byte it reached; the write fails only when 30 seconds pass
    /// without progress. Elsewhere each chunk is written and flushed through
    /// `std`'s `Stdout`; on Windows with the runtime floor it first waits up to
    /// 2 seconds for bytes PHP wrote through a stdout handle to be delivered, so
    /// they land before the chunk.
    ///
    /// A write failure is handled as in [`Self::execute_to_writer`].
    ///
    /// # Errors
    ///
    /// Returns a typed execution or standard-output error.
    pub fn execute_to_stdout(self) -> Result<ExecutionResult, CommandExecutionError> {
        let stdout = stdout::ChunkStdout::new().map_err(CommandExecutionError::Output)?;

        self.execute_to_writer(stdout)
    }
}

/// php-cli's usage text (`sapi/cli/php_cli.c` `php_cli_usage`, PHP License
/// 3.01) for the linked PHP version, naming the command `program`.
#[must_use]
pub fn usage(program: &str) -> String {
    let options = match ripht_php_sapi::PHP_VERSION_ID {
        ..80500 => USAGE_OPTIONS_8_4,
        80500..80600 => USAGE_OPTIONS,
        _ => USAGE_OPTIONS_8_6,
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
  -n               No configuration (ini) files will be used
  -d foo[=bar]     Define INI entry foo with value 'bar'
  -e               Generate extended information for debugger/profiler
  -f <file>        Parse and execute <file>.
  -h               This help
  -i               PHP information
  -l               Syntax check only (lint)
  -m               Show compiled in modules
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

  --repeat <count> Repeat script execution <count> times.
                   For internal purposes only.

";

/// php-cli 8.6's options: `-C` and `-q` are listed.
const USAGE_OPTIONS_8_6: &str =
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

  --repeat <count> Repeat script execution <count> times.
                   For internal purposes only.

";

/// php-cli 8.4's options: `-z`, and no `--ini=diff` or `--repeat`.
const USAGE_OPTIONS_8_4: &str =
    "  -a               Run as interactive shell (requires readline extension)
  -c <path>|<file> Look for php.ini file in this directory
  -n               No configuration (ini) files will be used
  -d foo[=bar]     Define INI entry foo with value 'bar'
  -e               Generate extended information for debugger/profiler
  -f <file>        Parse and execute <file>.
  -h               This help
  -i               PHP information
  -l               Syntax check only (lint)
  -m               Show compiled in modules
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

/// Return PHP's one-byte process exit status from an execution result.
#[must_use]
pub fn exit_code(result: &ExecutionResult) -> u8 {
    (result.exit_status() as u32 & 0xff) as u8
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

/// PHP configuration inputs collected without applying them to an engine.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub struct CommandStartup {
    /// The requested INI file policy.
    pub ini: IniSelection,
    /// Ordered `-d` operands, including duplicate names and their original bytes.
    pub directives: Vec<OsString>,
    /// Optional function selection applied before one PHP command executes.
    pub trace: Option<CommandTraceSelection>,
    /// Compile with extended statement information (`-e`).
    pub extended_info: bool,
    /// `-a` was given: php announces its interactive shell, which runs in
    /// place of a script.
    pub interactive: bool,
}

impl CommandStartup {
    /// The engine configuration php-cli starts with for these options, with
    /// `php_binary` as `PHP_BINARY`: the `cli` SAPI, php-cli's own functions,
    /// PHP's built-in defaults below php.ini, and on Unix an `extension_dir`
    /// default of `lib/php/extensions` beside the directory holding the
    /// resolved executable; no php.ini from the working directory, then the
    /// selected php.ini and each `-d` in order.
    ///
    /// # Errors
    ///
    /// Returns [`CommandConfigError`] for a path or directive that is not
    /// UTF-8, the `extension_dir` default included, or a `-d` with an empty
    /// name.
    pub fn sapi_config(
        &self,
        php_binary: &Path,
    ) -> Result<ripht_php_sapi::SapiConfig, CommandConfigError> {
        self.sapi_config_from(ripht_php_sapi::SapiConfig::new(), php_binary)
    }

    /// As [`sapi_config`](Self::sapi_config), starting from `base`'s startup
    /// entries; `-d` and the php.ini selection still come last.
    ///
    /// # Errors
    ///
    /// As [`sapi_config`](Self::sapi_config).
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
            config = config.ini_entry(key, value);
        }

        Ok(config)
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

/// The `extension_dir` default for a release tarball or runtime bundle rooted
/// at `root`: its `lib/php/extensions`. The compiled-in one names the build
/// machine's prefix. A canonical Windows root loses its `\\?\` prefix, which
/// PHP cannot open.
pub(crate) fn extension_dir(root: &Path) -> Result<String, CommandConfigError> {
    #[cfg(windows)]
    let root = dunce::simplified(root);

    root.join("lib")
        .join("php")
        .join("extensions")
        .into_os_string()
        .into_string()
        .map_err(|_| CommandConfigError::NonUtf8ExtensionDir)
}

/// A PHP command's options that no engine configuration can take.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CommandConfigError {
    /// The `PHP_BINARY` path is not UTF-8.
    NonUtf8Binary,
    /// The `-c` path is not UTF-8.
    NonUtf8IniPath,
    /// A `-d` directive is not UTF-8.
    NonUtf8Directive,
    /// A `-d` directive names no setting.
    EmptyIniKey,
    /// The default `extension_dir` path is not UTF-8.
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

/// Launch-time function selection for one PHP command.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub struct CommandTraceSelection {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl CommandTraceSelection {
    /// Convert the command selection into the engine's trace matcher input.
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

/// PHP's INI file selection before startup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub enum IniSelection {
    /// Use PHP's ordinary configuration file search.
    #[default]
    Default,
    /// Ignore configuration files (`-n`) when no `-c` path was supplied.
    Ignore,
    /// Use the supplied configuration path (`-c`), even if `-n` also appeared.
    Path(OsString),
}

/// A malformed or unsupported PHP CLI command line.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CommandParseError {
    /// php refuses the option: unknown, missing its operand, or `-:`. php
    /// prints this and its usage, and exits 1.
    Option(OptionError),
    /// php refuses the combination of options (`You can use -f only once.`),
    /// printing the message on stdout and exiting 1.
    Parameter(&'static str),
    /// A trace option requiring a pattern had none.
    MissingOperand {
        /// The trace option's name.
        option: &'static str,
    },
    /// PHP recognizes the option, but this command API does not support it.
    UnsupportedOption {
        /// The unsupported option name.
        option: OsString,
    },
    /// A trace option's pattern was not valid UTF-8.
    NonUnicodeTracePattern,
    /// Exclusions without an include pattern cannot select any function.
    TraceRequiresInclude,
    /// Trace selection was attached to a non-executing PHP action.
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
            Self::NonUnicodeTracePattern => write!(formatter, "trace pattern is not UTF-8"),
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
    trace: &mut Option<CommandTraceSelection>,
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
        .ok_or(CommandParseError::NonUnicodeTracePattern)?;
    if pattern.is_empty() {
        return Err(CommandParseError::MissingOperand { option });
    }

    let trace = trace.get_or_insert_with(|| CommandTraceSelection {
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
        for root in [r"C:\ripht", r"\\?\C:\ripht"] {
            assert_eq!(
                extension_dir(Path::new(root)),
                Ok(r"C:\ripht\lib\php\extensions".to_string()),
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
