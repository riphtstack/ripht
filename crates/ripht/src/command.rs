//! PHP CLI parsing and execution without application command policy.

mod stdout;

use std::cell::RefCell;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::Engine;
use crate::advanced::execution::{SinkResult, TracePatterns};
use crate::execution::{
    CliCommand, CliRequest, CliRequestError, ExecutionContext, ExecutionError, ExecutionResult,
};

/// A parsed PHP CLI invocation, excluding the executable name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// The requested PHP operation and its program arguments.
    pub action: CommandAction,
    /// Configuration inputs evaluated before PHP engine startup.
    pub startup: CommandStartup,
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

    fn parse_options(args: &[OsString], trace_options: bool) -> Result<Self, CommandParseError> {
        let mut startup = CommandStartup::default();
        let mut action = None;
        let mut inspection = None;
        let mut index = 0;

        while let Some(token) = args.get(index) {
            let bytes = token.as_encoded_bytes();

            if trace_options
                && matches!(
                    action.as_ref(),
                    Some(CommandAction::Script { .. } | CommandAction::Inline { .. })
                )
                && (bytes == b"--trace"
                    || bytes.starts_with(b"--trace=")
                    || bytes == b"--trace-exclude"
                    || bytes.starts_with(b"--trace-exclude="))
            {
                action = action.map(|selected| with_arguments(selected, &args[index..]));
                break;
            }

            if bytes == b"--" {
                action = Some(with_arguments(
                    action.unwrap_or(CommandAction::Stdin {
                        arguments: Vec::new(),
                    }),
                    &args[index + 1..],
                ));
                break;
            }

            if bytes.first() != Some(&b'-') || bytes.len() == 1 {
                action = Some(with_positional(action, &args[index..]));
                break;
            }

            if bytes.get(1) == Some(&b'-') {
                if trace_options && parse_trace_option(args, &mut index, &mut startup.trace)? {
                    index += 1;
                    continue;
                }

                parse_long_option(args, &mut index, &mut action)?;
                if inspection.is_none() && matches!(bytes, b"--version") {
                    inspection = action.clone();
                }
                index += 1;
                continue;
            }

            let mut position = 1;

            while position < bytes.len() {
                let option = bytes[position];

                match option {
                    b'n' => {
                        if !matches!(startup.ini, IniSelection::Path(_)) {
                            startup.ini = IniSelection::Ignore;
                        }
                    }
                    b'h' | b'v' | b'i' | b'm' => {
                        let selected = match option {
                            b'h' => CommandAction::Help,
                            b'v' => CommandAction::Version,
                            b'i' => CommandAction::Info,
                            b'm' => CommandAction::Modules,
                            _ => unreachable!("inspection option was matched"),
                        };
                        if inspection.is_none() && option != b'h' {
                            inspection = Some(selected.clone());
                        }
                        action = Some(selected);
                    }
                    b'l' => action = Some(lint_action(action.take())?),
                    b'c' | b'd' | b'f' | b'r' => {
                        let value = if position + 1 < bytes.len() {
                            suffix(token, position + 1)?
                        } else {
                            index += 1;
                            args.get(index)
                                .cloned()
                                .ok_or(CommandParseError::MissingOperand {
                                    option: option_name(option),
                                })?
                        };

                        match option {
                            b'c' => startup.ini = IniSelection::Path(value),
                            b'd' => startup.directives.push(value),
                            b'f' => action = Some(script_action(action.take(), value)?),
                            b'r' => action = Some(inline_action(action.take(), value)?),
                            _ => unreachable!("the option has an operand"),
                        }

                        break;
                    }
                    b'a' | b'B' | b'E' | b'F' | b'H' | b'R' | b'S' | b'e' | b's' | b't' | b'w' => {
                        return Err(CommandParseError::UnsupportedOption {
                            option: OsString::from(option_name(option)),
                        });
                    }
                    _ => {
                        return Err(CommandParseError::UnknownOption {
                            option: token.clone(),
                        });
                    }
                }

                position += 1;
            }

            index += 1;
        }

        let action = inspection.or(action).unwrap_or(CommandAction::Stdin {
            arguments: Vec::new(),
        });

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

        Ok(Self { action, startup })
    }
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
    /// Check PHP syntax without executing a program.
    Lint {
        /// A script path, or `None` to lint standard input.
        path: Option<OsString>,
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

/// A PHP command prepared for the configured engine.
#[derive(Debug)]
pub enum PreparedCommand {
    /// A named PHP script with its byte-preserving program arguments.
    Script(ExecutionContext),
    /// A native interpreter command such as inline source, lint, or phpinfo.
    Native(CliCommand),
}

/// Preparation, execution, or output failure for a PHP command.
#[derive(Debug)]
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
            Self::Lint { path: Some(path) } => request
                .build_lint(PathBuf::from(path))
                .map(PreparedCommand::Native)
                .map_err(CommandExecutionError::Request),
            Self::Lint { path: None } => Ok(PreparedCommand::Native(request.build_lint_stdin())),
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
            Self::Ini { .. } | Self::Help | Self::Version => {
                Err(CommandExecutionError::UnsupportedAction)
            }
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
        mut writer: W,
    ) -> Result<ExecutionResult, CommandExecutionError> {
        let output_error = Rc::new(RefCell::new(None));
        let callback_error = Rc::clone(&output_error);
        let on_output = move |chunk: &[u8]| match writer.write_all(chunk) {
            Ok(()) => SinkResult::Continue,
            Err(error) => {
                *callback_error.borrow_mut() = Some(error);
                SinkResult::Closed
            }
        };
        let result = match self {
            Self::Script(context) => Engine::execute_streaming_fallible(context, on_output),
            Self::Native(command) => Engine::execute_cli_streaming_fallible(command, on_output),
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
pub struct CommandStartup {
    /// The requested INI file policy.
    pub ini: IniSelection,
    /// Ordered `-d` operands, including duplicate names and their original bytes.
    pub directives: Vec<OsString>,
    /// Optional function selection applied before one PHP command executes.
    pub trace: Option<CommandTraceSelection>,
}

/// Launch-time function selection for one PHP command.
#[derive(Clone, Debug, Eq, PartialEq)]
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
pub enum CommandParseError {
    /// An option requiring a following operand had none.
    MissingOperand {
        /// The short or long PHP option name.
        option: &'static str,
    },
    /// The option is not part of the PHP CLI grammar.
    UnknownOption {
        /// The unrecognized original argument.
        option: OsString,
    },
    /// PHP recognizes the option, but this command API does not support it.
    UnsupportedOption {
        /// The unsupported option name.
        option: OsString,
    },
    /// A single invocation selected incompatible execution modes.
    ConflictingModes,
    /// A source-selecting option was supplied more than once.
    DuplicateMode {
        /// The repeated option name.
        option: &'static str,
    },
    /// An attached option operand cannot be represented on this platform.
    NonUnicodeOperand,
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
            Self::MissingOperand { option } => write!(formatter, "{option} requires an operand"),
            Self::UnknownOption { option } => {
                write!(
                    formatter,
                    "unknown PHP option: {}",
                    option.to_string_lossy()
                )
            }
            Self::UnsupportedOption { option } => {
                write!(
                    formatter,
                    "unsupported PHP option: {}",
                    option.to_string_lossy()
                )
            }
            Self::ConflictingModes => write!(formatter, "conflicting PHP execution modes"),
            Self::DuplicateMode { option } => {
                write!(formatter, "{option} was supplied more than once")
            }
            Self::NonUnicodeOperand => {
                write!(
                    formatter,
                    "attached PHP option operand cannot be represented"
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
) -> Result<bool, CommandParseError> {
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
        _ if bytes.starts_with(b"--trace=") => ("--trace", suffix(token, 8)?),
        _ if bytes.starts_with(b"--trace-exclude=") => ("--trace-exclude", suffix(token, 16)?),
        _ => return Ok(false),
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

    Ok(true)
}

fn parse_long_option(
    args: &[OsString],
    index: &mut usize,
    action: &mut Option<CommandAction>,
) -> Result<(), CommandParseError> {
    let token = &args[*index];

    match token.as_encoded_bytes() {
        b"--help" => *action = Some(CommandAction::Help),
        b"--version" => *action = Some(CommandAction::Version),
        b"--ini" => *action = Some(CommandAction::Ini { diff: false }),
        b"--ini=diff" => *action = Some(CommandAction::Ini { diff: true }),
        b"--rf" | b"--rc" | b"--re" | b"--ri" | b"--rz" => {
            *index += 1;
            let name = args
                .get(*index)
                .cloned()
                .ok_or(CommandParseError::MissingOperand {
                    option: reflection_option(token.as_encoded_bytes()),
                })?;

            *action = Some(CommandAction::Reflection {
                target: reflection_target(token.as_encoded_bytes()),
                name,
            });
        }
        bytes
            if bytes.starts_with(b"--rf=")
                || bytes.starts_with(b"--rc=")
                || bytes.starts_with(b"--re=")
                || bytes.starts_with(b"--ri=")
                || bytes.starts_with(b"--rz=") =>
        {
            let name = suffix(token, 5)?;
            if name.is_empty() {
                return Err(CommandParseError::MissingOperand {
                    option: reflection_option(&bytes[..4]),
                });
            }

            *action = Some(CommandAction::Reflection {
                target: reflection_target(&bytes[..4]),
                name,
            });
        }
        b"--repeat" => {
            return Err(CommandParseError::UnsupportedOption {
                option: token.clone(),
            });
        }
        _ => {
            return Err(CommandParseError::UnknownOption {
                option: token.clone(),
            });
        }
    }

    Ok(())
}

fn reflection_option(option: &[u8]) -> &'static str {
    match option {
        b"--rf" => "--rf",
        b"--rc" => "--rc",
        b"--re" => "--re",
        b"--ri" => "--ri",
        b"--rz" => "--rz",
        _ => unreachable!("reflection option was recognized"),
    }
}

fn reflection_target(option: &[u8]) -> ReflectionTarget {
    match option {
        b"--rf" => ReflectionTarget::Function,
        b"--rc" => ReflectionTarget::Class,
        b"--re" => ReflectionTarget::Extension,
        b"--ri" => ReflectionTarget::ExtensionInfo,
        b"--rz" => ReflectionTarget::ZendExtension,
        _ => unreachable!("reflection option was recognized"),
    }
}

fn option_name(option: u8) -> &'static str {
    match option {
        b'c' => "-c",
        b'd' => "-d",
        b'f' => "-f",
        b'r' => "-r",
        b'a' => "-a",
        b'B' => "-B",
        b'E' => "-E",
        b'F' => "-F",
        b'H' => "-H",
        b'R' => "-R",
        b'S' => "-S",
        b'e' => "-e",
        b's' => "-s",
        b't' => "-t",
        b'w' => "-w",
        _ => unreachable!("option was recognized"),
    }
}

fn script_action(
    action: Option<CommandAction>,
    path: OsString,
) -> Result<CommandAction, CommandParseError> {
    match action {
        Some(CommandAction::Inline { .. }) => Err(CommandParseError::ConflictingModes),
        Some(CommandAction::Script { .. }) => {
            Err(CommandParseError::DuplicateMode { option: "-f" })
        }
        Some(CommandAction::Lint { path: Some(_) }) => {
            Err(CommandParseError::DuplicateMode { option: "-f" })
        }
        Some(CommandAction::Lint { path: None }) => Ok(CommandAction::Lint { path: Some(path) }),
        _ => Ok(CommandAction::Script {
            path,
            arguments: Vec::new(),
        }),
    }
}

fn inline_action(
    action: Option<CommandAction>,
    code: OsString,
) -> Result<CommandAction, CommandParseError> {
    match action {
        Some(CommandAction::Inline { .. }) => {
            return Err(CommandParseError::DuplicateMode { option: "-r" });
        }
        Some(CommandAction::Script { .. } | CommandAction::Lint { .. }) => {
            return Err(CommandParseError::ConflictingModes);
        }
        _ => {}
    }

    Ok(CommandAction::Inline {
        code,
        arguments: Vec::new(),
    })
}

fn lint_action(action: Option<CommandAction>) -> Result<CommandAction, CommandParseError> {
    match action {
        Some(CommandAction::Inline { .. }) => Err(CommandParseError::ConflictingModes),
        Some(CommandAction::Script { path, .. }) => Ok(CommandAction::Lint { path: Some(path) }),
        Some(CommandAction::Lint { path }) => Ok(CommandAction::Lint { path }),
        _ => Ok(CommandAction::Lint { path: None }),
    }
}

fn with_positional(action: Option<CommandAction>, remaining: &[OsString]) -> CommandAction {
    match action {
        None => CommandAction::Script {
            path: remaining[0].clone(),
            arguments: remaining[1..].to_vec(),
        },
        Some(CommandAction::Lint { path: None }) => CommandAction::Lint {
            path: Some(remaining[0].clone()),
        },
        Some(existing) => with_arguments(existing, remaining),
    }
}

fn with_arguments(action: CommandAction, arguments: &[OsString]) -> CommandAction {
    match action {
        CommandAction::Script { path, .. } => CommandAction::Script {
            path,
            arguments: arguments.to_vec(),
        },
        CommandAction::Inline { code, .. } => CommandAction::Inline {
            code,
            arguments: arguments.to_vec(),
        },
        CommandAction::Stdin { .. } => CommandAction::Stdin {
            arguments: arguments.to_vec(),
        },
        existing => existing,
    }
}

#[cfg(unix)]
fn suffix(token: &OsStr, start: usize) -> Result<OsString, CommandParseError> {
    use std::os::unix::ffi::OsStringExt;

    Ok(OsString::from_vec(
        token.as_encoded_bytes()[start..].to_vec(),
    ))
}

#[cfg(not(unix))]
fn suffix(token: &OsStr, start: usize) -> Result<OsString, CommandParseError> {
    token
        .to_str()
        .and_then(|value| value.get(start..))
        .map(OsString::from)
        .ok_or(CommandParseError::NonUnicodeOperand)
}
