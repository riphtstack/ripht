//! [`CliRequest`] configures PHP CLI-style `php.ini` defaults (no output
//! buffering, implicit flush, unlimited execution time, plain-text errors) and
//! minimal `$_SERVER` entries without HTTP fields. Use [`CliRequest::build`]
//! to run a PHP script file, or the `build_*` command builders with
//! [`Engine::execute_cli`](crate::Engine::execute_cli) for interpreter modes
//! like `php -r`, `php -l`, `php -i`, and `php -m`.
//!
//! # Examples
//!
//! ```rust,no_run
//! use ripht_php_sapi::{CliRequest, Engine};
//!
//! let ctx = CliRequest::new()
//!     .arg("--loud")
//!     .input("Rust\n")
//!     .build("bin/console")?;
//!
//! let result = Engine::execute(ctx)?;
//! println!("{} (exit {})", result.text(), result.exit_status());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::path::{Path, PathBuf};

use crate::execution::{ExecutionContext, names};
use crate::sapi::{ServerVars, path_bytes};

#[cfg(feature = "tracing")]
use tracing::debug;

/// Error returned when [`CliRequest`] cannot build a request or command.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CliRequestError {
    /// No file exists at the given script path.
    ScriptNotFound(PathBuf),
}

impl std::error::Error for CliRequestError {}

impl std::fmt::Display for CliRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScriptNotFound(path) => {
                write!(f, "Script not found: {}", path.display())
            }
        }
    }
}

/// Builder for CLI-style PHP script executions and `php`-style CLI commands.
///
/// Configures `$argv` arguments, `php://input` bytes, environment variables,
/// and per-request `php.ini` overrides with stock PHP CLI defaults
/// (`html_errors=0`, `implicit_flush=1`, `output_buffering=0`,
/// `max_execution_time=0`, `max_input_time=-1`). Call [`build`](Self::build)
/// for a script file, or one of the `build_*` methods for an interpreter
/// command executed with [`Engine::execute_cli`](crate::Engine::execute_cli).
///
/// PHP runs in the host process's current directory.
///
/// Its [`Debug`](std::fmt::Debug) output holds names, the input's length, and
/// the number of arguments, never their values.
#[derive(Clone)]
pub struct CliRequest {
    stdin: Vec<u8>,
    argv: Vec<Vec<u8>>,
    env_vars: Vec<(String, String)>,
    ini_overrides: Vec<(String, String)>,
}

/// A prepared PHP interpreter command such as `php -r`, `php -l`, `php -i`, or
/// `php -m`.
///
/// Construct one from [`CliRequest`] (`build_inline`, `build_lint`,
/// `build_info`, `build_modules`, and siblings) and run it with
/// [`Engine::execute_cli`](crate::Engine::execute_cli) or
/// [`Engine::execute_cli_streaming`](crate::Engine::execute_cli_streaming).
///
/// Its [`Debug`](std::fmt::Debug) output holds the length of inline code,
/// never the code.
#[derive(Debug, Clone)]
pub struct CliCommand {
    pub(crate) context: ExecutionContext,
    pub(crate) mode: CliCommandMode,
}

#[derive(Debug, Clone)]
pub(crate) enum CliCommandMode {
    Inline(Source),
    Stdin,
    LintFile(PathBuf),
    LintStdin,
    LineLoop {
        begin: Option<Source>,
        each: Option<CliLineAction>,
        end: Option<Source>,
    },
    Strip(Option<PathBuf>),
    Highlight(Option<PathBuf>),
    Interactive,
    Info,
    Version,
    IniConfig,
    IniDiff,
    Modules,
    ModuleInfo(Vec<u8>),
}

/// Inline PHP code, which `Debug` prints as its length.
#[derive(Clone)]
pub(crate) struct Source(pub(crate) Vec<u8>);

impl std::fmt::Debug for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} bytes", self.0.len())
    }
}

/// Per-line action for a `php -R` or `php -F` stdin loop built with
/// [`CliRequest::build_line_loop`].
///
/// Its [`Debug`](std::fmt::Debug) output holds the length of the code, never
/// the code.
#[derive(Clone, PartialEq, Eq)]
pub enum CliLineAction {
    /// `-R`: inline PHP code (without `<?php` tags), compiled as
    /// `Command line run code` and run once per line of process stdin.
    Code(Vec<u8>),
    /// `-F`: path to a PHP script opened and run once per line of process stdin.
    Script(PathBuf),
}

impl std::fmt::Debug for CliLineAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code(code) => write!(formatter, "Code({} bytes)", code.len()),
            Self::Script(path) => write!(formatter, "Script({path:?})"),
        }
    }
}

/// php-cli turns `register_argc_argv` on before PHP 8.5; from 8.5 it keeps
/// PHP's default of off.
const REGISTER_ARGC_ARGV: &str = if cfg!(php_8_5) { "0" } else { "1" };

impl std::fmt::Debug for CliRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CliRequest")
            .field("stdin_len", &self.stdin.len())
            .field("arg_count", &self.argv.len())
            .field("env_vars", &names(&self.env_vars))
            .field("ini_overrides", &names(&self.ini_overrides))
            .finish()
    }
}

impl Default for CliRequest {
    fn default() -> Self {
        Self {
            stdin: Default::default(),
            argv: Default::default(),
            env_vars: Default::default(),
            ini_overrides: vec![
                (
                    "register_argc_argv".to_string(),
                    REGISTER_ARGC_ARGV.to_string(),
                ),
                ("html_errors".to_string(), "0".to_string()),
                ("implicit_flush".to_string(), "1".to_string()),
                ("max_input_time".to_string(), "-1".to_string()),
                ("output_buffering".to_string(), "0".to_string()),
                ("max_execution_time".to_string(), "0".to_string()),
            ],
        }
    }
}

impl CliRequest {
    /// Creates a CLI request preconfigured with PHP CLI `php.ini` defaults.
    ///
    /// As in stock `php-cli`, `display_errors` is left untouched so it inherits
    /// from [`SapiConfig`](crate::SapiConfig) and `php.ini`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one CLI argument to `$argv` (after `$argv[0]`).
    ///
    /// Accepts raw bytes so non-UTF-8 arguments from the shell pass through
    /// unchanged. `&str`, `String`, and `Vec<u8>` all satisfy the bound.
    #[must_use]
    pub fn arg(mut self, s: impl Into<Vec<u8>>) -> Self {
        self.argv.push(s.into());
        self
    }

    /// Appends multiple CLI arguments to `$argv`. See [`CliRequest::arg`] for
    /// raw-byte handling.
    #[must_use]
    pub fn args<I, S>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Vec<u8>>,
    {
        self.argv.extend(
            iter.into_iter()
                .map(|s| s.into()),
        );

        self
    }

    /// Supplies bytes that the PHP script reads from `php://input`.
    ///
    /// This populates `php://input` only; PHP's `STDIN` constant remains bound
    /// to the host process's real standard input. Console scripts that accept
    /// in-process input from Rust should read `php://input`.
    #[must_use]
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = bytes.into();
        self
    }

    /// Adds an environment variable visible to PHP via `getenv()` and `$_ENV`.
    #[must_use]
    pub fn env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));
        self
    }

    /// Adds multiple environment variables. See [`CliRequest::env`].
    #[must_use]
    pub fn envs<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env_vars.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );

        self
    }

    /// Adds a per-request `php.ini` override applied for this run and restored
    /// afterwards.
    #[must_use]
    pub fn ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));
        self
    }

    /// Adds multiple per-request `php.ini` overrides. See [`CliRequest::ini`].
    #[must_use]
    pub fn ini_overrides<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.ini_overrides.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );
        self
    }

    /// Builds a `php -r` command that evaluates inline PHP code (without
    /// `<?php` tags). `__FILE__` reports `Command line code`.
    #[must_use]
    pub fn build_inline(self, code: impl Into<Vec<u8>>) -> CliCommand {
        self.command(CliCommandMode::Inline(Source(code.into())), true)
    }

    /// Builds a command that executes PHP source read from the host process's
    /// standard input. [`input`](Self::input) fills `php://input` and does not
    /// replace process stdin.
    #[must_use]
    pub fn build_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Stdin, true)
    }

    /// Builds a `php -l <path>` syntax-check command using PHP's native lint
    /// compiler.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `path` does not exist.
    pub fn build_lint(
        self,
        path: impl AsRef<Path>,
    ) -> Result<CliCommand, CliRequestError> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(CliRequestError::ScriptNotFound(path));
        }

        Ok(self.command(CliCommandMode::LintFile(path), false))
    }

    /// Builds a `php -l` syntax-check command that reads PHP source from the
    /// host process's standard input.
    #[must_use]
    pub fn build_lint_stdin(self) -> CliCommand {
        self.command(CliCommandMode::LintStdin, false)
    }

    /// Builds a `php -B`/`-R`/`-F`/`-E` line-processing command.
    ///
    /// `begin` runs once before reading stdin, `each` runs for every line of
    /// process stdin (with `$argn` set to the current line and `$argi` to its
    /// 1-based line number) as long as the exit status stays `0`, and `end`
    /// runs once at the end.
    ///
    /// `$argv[0]` is `Standard input code`, or the script path under
    /// [`CliLineAction::Script`]. If that script cannot be opened, PHP reports
    /// the error on stderr on the first line and exits with status `1`,
    /// matching `php-cli`.
    #[must_use]
    pub fn build_line_loop(
        self,
        begin: Option<Vec<u8>>,
        each: Option<CliLineAction>,
        end: Option<Vec<u8>>,
    ) -> CliCommand {
        let script = match &each {
            Some(CliLineAction::Script(path)) => Some(path.clone()),
            _ => None,
        };
        let mode = CliCommandMode::LineLoop {
            begin: begin.map(Source),
            each,
            end: end.map(Source),
        };
        match script {
            Some(path) => self.script_command(mode, &path),
            None => self.command(mode, true),
        }
    }

    /// Builds a `php -a` interactive shell command that reads code from the
    /// terminal or process stdin in a single request.
    ///
    /// `$argv[0]` is `Standard input code`, or `script` if given (named for
    /// parity with `php-cli`, not executed). Available only when
    /// [`Engine::has_interactive_shell`](crate::Engine::has_interactive_shell)
    /// returns `true`; otherwise execution fails with
    /// [`ExecutionError::InteractiveShellUnavailable`](crate::ExecutionError::InteractiveShellUnavailable).
    #[must_use]
    pub fn build_interactive(self, script: Option<&Path>) -> CliCommand {
        match script {
            Some(path) => {
                self.script_command(CliCommandMode::Interactive, path)
            }
            None => self.command(CliCommandMode::Interactive, true),
        }
    }

    /// Builds a `php -w <path>` command that outputs source with comments and
    /// extra whitespace removed.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `path` does not exist.
    pub fn build_strip(
        self,
        path: impl AsRef<Path>,
    ) -> Result<CliCommand, CliRequestError> {
        let path = existing(path.as_ref())?;
        Ok(self.command(CliCommandMode::Strip(Some(path)), false))
    }

    /// Builds a `php -w` command that strips comments and extra whitespace from
    /// PHP source read from process stdin.
    #[must_use]
    pub fn build_strip_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Strip(None), false)
    }

    /// Builds a `php -s <path>` command that outputs syntax-highlighted HTML
    /// colored by PHP's `highlight.*` INI settings.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `path` does not exist.
    pub fn build_highlight(
        self,
        path: impl AsRef<Path>,
    ) -> Result<CliCommand, CliRequestError> {
        let path = existing(path.as_ref())?;
        Ok(self.command(CliCommandMode::Highlight(Some(path)), false))
    }

    /// Builds a `php -s` command that outputs syntax-highlighted HTML for PHP
    /// source read from process stdin.
    #[must_use]
    pub fn build_highlight_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Highlight(None), false)
    }

    /// Builds a `php -i` command that prints PHP's configuration and extension
    /// info (`phpinfo()`).
    #[must_use]
    pub fn build_info(self) -> CliCommand {
        self.command(CliCommandMode::Info, false)
    }

    /// Builds a `php -v` command that prints PHP's version banner.
    #[must_use]
    pub fn build_version(self) -> CliCommand {
        self.command(CliCommandMode::Version, false)
    }

    /// Builds a `php --ini` command that prints the loaded `php.ini` path and
    /// scanned `.ini` files.
    #[must_use]
    pub fn build_ini_config(self) -> CliCommand {
        self.command(CliCommandMode::IniConfig, false)
    }

    /// Builds a `php --ini=diff` command that prints every INI directive whose
    /// value differs from PHP's built-in default.
    ///
    /// On PHP 8.4 (which does not track built-in defaults per entry), this
    /// prints only the heading.
    #[must_use]
    pub fn build_ini_diff(self) -> CliCommand {
        self.command(CliCommandMode::IniDiff, false)
    }

    /// Builds a `php -m` command that lists loaded PHP and Zend extensions.
    #[must_use]
    pub fn build_modules(self) -> CliCommand {
        self.command(CliCommandMode::Modules, false)
    }

    /// Builds a `php --ri <name>` command that prints info for one loaded
    /// extension.
    #[must_use]
    pub fn build_module_info(self, name: impl Into<Vec<u8>>) -> CliCommand {
        self.command(CliCommandMode::ModuleInfo(name.into()), false)
    }

    /// A command whose program is the script at `path`, as spelled: its
    /// `PHP_SELF`, `SCRIPT_FILENAME` and `$argv[0]`, as [`build`](Self::build)
    /// names a script.
    fn script_command(self, mode: CliCommandMode, path: &Path) -> CliCommand {
        let name = path_bytes(path);
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script(name.clone(), name.clone())
            .cli_argv(std::iter::once(name).chain(self.argv));

        CliCommand {
            context: ExecutionContext {
                script_path: PathBuf::new(),
                server_vars: vars,
                input: self.stdin,
                env_vars: self.env_vars,
                ini_overrides: self.ini_overrides,
                log_to_stderr: true,
                router: None,
                trace_patterns: None,
            },
            mode,
        }
    }

    fn command(self, mode: CliCommandMode, program_argv: bool) -> CliCommand {
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script("Standard input code", "");

        if program_argv {
            vars.cli_argv(
                std::iter::once(b"Standard input code".to_vec())
                    .chain(self.argv),
            );
        }

        let script_path = match &mode {
            CliCommandMode::LintFile(path) => path.clone(),
            _ => PathBuf::new(),
        };

        CliCommand {
            context: ExecutionContext {
                script_path,
                server_vars: vars,
                input: self.stdin,
                env_vars: self.env_vars,
                ini_overrides: self.ini_overrides,
                log_to_stderr: true,
                router: None,
                trace_patterns: None,
            },
            mode,
        }
    }

    /// Builds an [`ExecutionContext`] for running `script_path` as a CLI
    /// script.
    ///
    /// Prepends `script_path` as `$argv[0]` exactly as spelled (relative paths
    /// stay relative), followed by any arguments added with [`arg`](Self::arg)
    /// or [`args`](Self::args).
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `script_path` does not
    /// exist.
    pub fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, CliRequestError> {
        let script_path = script_path
            .as_ref()
            .to_path_buf();

        #[cfg(feature = "tracing")]
        debug!(
            script_path = %script_path.display(),
            arg_count = self.argv.len(),
            "Building CLI request"
        );

        if !script_path.exists() {
            return Err(CliRequestError::ScriptNotFound(script_path));
        }

        // PHP CLI preserves the script token supplied by its caller. The resolved
        // file identity comes from the executor, but argv[0] and the CLI script
        // globals must retain relative or absolute invocation spelling.
        let script_invocation = path_bytes(&script_path);
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script(script_invocation.clone(), script_invocation.clone())
            .cli_argv(std::iter::once(script_invocation).chain(self.argv));

        Ok(ExecutionContext {
            script_path,
            server_vars: vars,
            input: self.stdin,
            env_vars: self.env_vars,
            ini_overrides: self.ini_overrides,
            log_to_stderr: true,
            router: None,
            trace_patterns: None,
        })
    }

    /// Builds an [`ExecutionContext`] that mimics invoking the interpreter
    /// itself (as `php -v` or `php -r` does) rather than a named script.
    ///
    /// `PHP_SELF`, `SCRIPT_NAME`, `SCRIPT_FILENAME`, and `PATH_TRANSLATED` are
    /// left blank and no `$argv` is synthesized. The script at `script_path`
    /// still runs, and arguments added with [`arg`](Self::arg) are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `script_path` does not
    /// exist.
    pub fn build_interpreter_probe(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, CliRequestError> {
        let script_path = script_path
            .as_ref()
            .to_path_buf();

        #[cfg(feature = "tracing")]
        debug!(
            script_path = %script_path.display(),
            "Building CLI interpreter probe request"
        );

        if !script_path.exists() {
            return Err(CliRequestError::ScriptNotFound(script_path));
        }

        let mut vars = ServerVars::cli_defaults();
        vars.cli_script("", "");

        Ok(ExecutionContext {
            script_path,
            server_vars: vars,
            input: self.stdin,
            env_vars: self.env_vars,
            ini_overrides: self.ini_overrides,
            log_to_stderr: true,
            router: None,
            trace_patterns: None,
        })
    }
}

/// `path`, when it exists.
fn existing(path: &Path) -> Result<PathBuf, CliRequestError> {
    if !path.exists() {
        return Err(CliRequestError::ScriptNotFound(path.to_path_buf()));
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    fn php_script_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/php_scripts")
            .join(name)
    }

    #[test]
    fn debug_output_names_request_data_without_its_values() {
        let request = CliRequest {
            ini_overrides: Vec::new(),
            ..CliRequest::new()
        }
        .arg("--password=abc")
        .input("password=abc")
        .env("APP_KEY", "abc")
        .ini("session.save_path", "tcp://cache?auth=abc");

        assert_eq!(
            format!("{request:?}"),
            r#"CliRequest { stdin_len: 12, arg_count: 1, env_vars: ["APP_KEY"], ini_overrides: ["session.save_path"] }"#
        );
    }

    #[test]
    fn debug_output_gives_the_length_of_inline_source() {
        let inline = CliRequest::new().build_inline("login('abc');");
        let line_loop = CliRequest::new().build_line_loop(
            Some(b"$a = 1;".to_vec()),
            Some(CliLineAction::Code(b"login('abc');".to_vec())),
            None,
        );

        assert!(
            format!("{inline:?}").ends_with("mode: Inline(13 bytes) }"),
            "{inline:?}"
        );
        assert!(
            format!("{line_loop:?}").ends_with(
                "mode: LineLoop { begin: Some(7 bytes), each: Some(Code(13 bytes)), end: None } }"
            ),
            "{line_loop:?}"
        );
    }

    #[test]
    fn test_cli_request_sets_log_to_stderr() {
        let script_path = php_script_path("hello.php");

        let ctx = CliRequest::new()
            .build(&script_path)
            .expect("failed to build CLI request");

        assert!(
            ctx.log_to_stderr,
            "CLI request should set log_to_stderr to true"
        );
    }

    #[test]
    fn test_interpreter_probe_blanks_script_globals_and_omits_argv() {
        let script_path = php_script_path("hello.php");

        let ctx = CliRequest::new()
            .arg("ignored")
            .build_interpreter_probe(&script_path)
            .expect("failed to build CLI interpreter probe");

        let vars = ctx
            .server_vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_slice()))
            .collect::<std::collections::HashMap<_, _>>();

        for key in [
            "SCRIPT_FILENAME",
            "SCRIPT_NAME",
            "PATH_TRANSLATED",
            "PHP_SELF",
        ] {
            assert!(
                vars.get(key)
                    .is_some_and(|value| value.is_empty()),
                "interpreter probe must blank {key}"
            );
        }

        let cstring_vars = ctx
            .server_vars
            .into_cstring_pairs()
            .expect("no NUL");
        assert_eq!(
            cstring_vars.request_argv(),
            (0, std::ptr::null_mut()),
            "interpreter probe must not synthesize PHP argv"
        );
    }

    pub(crate) fn test_cli_execution_captures_messages() {
        use crate::Engine;

        let script_path = php_script_path("error_log_test.php");

        let ctx = CliRequest::new()
            .build(&script_path)
            .expect("failed to build CLI request");

        let result = Engine::execute(ctx).expect("execution should succeed");

        assert!(
            result
                .messages()
                .any(|_| true),
            "CLI execution should capture error_log messages"
        );

        assert!(
            result.messages().any(|m| m
                .message
                .contains("Test error log message")),
            "Should contain the error_log message"
        );
    }
}
