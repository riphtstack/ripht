//! CLI request builder for command-line style execution.
//!
//! Provides minimal `$_SERVER` variables (no HTTP context). Use for
//! scripts that expect CLI-style invocation.

use std::path::{Path, PathBuf};

use crate::execution::ExecutionContext;
use crate::sapi::ServerVars;

#[cfg(feature = "tracing")]
use tracing::debug;

/// Errors from building a CLI request.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CliRequestError {
    /// The script path did not exist on disk.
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

/// Builder for CLI-style PHP requests.
///
/// Configure arguments, stdin, environment, and INI overrides.
#[derive(Debug, Clone)]
pub struct CliRequest {
    stdin: Vec<u8>,
    argv: Vec<Vec<u8>>,
    working_dir: Option<PathBuf>,
    env_vars: Vec<(String, String)>,
    ini_overrides: Vec<(String, String)>,
}

/// A PHP command whose source is supplied by the interpreter rather than a
/// normal script request.
#[derive(Debug, Clone)]
pub struct CliCommand {
    pub(crate) context: ExecutionContext,
    pub(crate) mode: CliCommandMode,
}

#[derive(Debug, Clone)]
pub(crate) enum CliCommandMode {
    Inline(Vec<u8>),
    Stdin,
    LintFile(PathBuf),
    LintStdin,
    LineLoop {
        begin: Option<Vec<u8>>,
        each: Option<CliLineAction>,
        end: Option<Vec<u8>>,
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

/// What `php -R` or `php -F` runs for each line of standard input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliLineAction {
    /// `-R`: code, without PHP opening tags, compiled as `Command line run code`.
    Code(Vec<u8>),
    /// `-F`: a script, opened afresh for each line.
    Script(PathBuf),
}

/// php-cli turns `register_argc_argv` on before PHP 8.5; from 8.5 it keeps
/// PHP's default of off.
const REGISTER_ARGC_ARGV: &str = if cfg!(php_8_5) { "0" } else { "1" };

impl Default for CliRequest {
    fn default() -> Self {
        Self {
            stdin: Default::default(),
            argv: Default::default(),
            working_dir: Default::default(),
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
    /// Creates a CLI request with PHP CLI-style `php.ini` defaults.
    ///
    /// As in stock php-cli, `display_errors` is not among them: it comes from
    /// the startup configuration and `php.ini`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one CLI argument.
    ///
    /// Bytes, not `String` -- argv carries raw bytes end to end (the internal
    /// `ServerVars::cli_argv` path is byte-exact). `&str` and `String`
    /// satisfy the bound; a caller holding an `OsString` passes `into_vec()`
    /// and keeps every byte the shell gave it.
    #[must_use]
    pub fn with_arg(mut self, s: impl Into<Vec<u8>>) -> Self {
        self.argv.push(s.into());
        self
    }

    /// Appends multiple CLI arguments; see [`CliRequest::with_arg`] for byte handling.
    #[must_use]
    pub fn with_args<I, S>(mut self, iter: I) -> Self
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

    /// Sets the request input bytes — the script reads them via
    /// `php://input`; the `STDIN` constant stays bound to the host
    /// process's real stdin.
    #[must_use]
    pub fn with_stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = bytes.into();
        self
    }

    /// Adds an environment variable visible to the script.
    #[must_use]
    pub fn with_env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));
        self
    }

    /// Adds multiple environment variables; see [`CliRequest::with_env`].
    #[must_use]
    pub fn with_envs<I, K, V>(mut self, iter: I) -> Self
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

    /// Adds a `php.ini` override applied for this request.
    #[must_use]
    pub fn with_ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));
        self
    }

    /// Adds multiple `php.ini` overrides; see [`CliRequest::with_ini`].
    #[must_use]
    pub fn with_ini_overrides<I, K, V>(mut self, iter: I) -> Self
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

    /// Sets the `$_SERVER['PWD']` working-directory value; it does not change
    /// the host process's working directory.
    #[must_use]
    pub fn with_working_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(path.into());

        self
    }

    /// Builds a `php -r` command. The code is parsed with PHP's native eval
    /// compiler and reports `__FILE__` as `Command line code`.
    #[must_use]
    pub fn build_inline(self, code: impl Into<Vec<u8>>) -> CliCommand {
        self.command(CliCommandMode::Inline(code.into()), true)
    }

    /// Builds a command that executes PHP source from the process's stdin.
    /// The caller supplies stdin as an open descriptor; `with_stdin` configures
    /// `php://input` and does not replace that descriptor.
    #[must_use]
    pub fn build_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Stdin, true)
    }

    /// Builds a `php -l <path>` command using PHP's native lint compiler.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] for a missing path.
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

    /// Builds a `php -l` command that lints source from process stdin.
    #[must_use]
    pub fn build_lint_stdin(self) -> CliCommand {
        self.command(CliCommandMode::LintStdin, false)
    }

    /// Builds php's `-B`/`-R`/`-F`/`-E` command: `begin` runs once, then
    /// `each` for every line of the process's stdin, with `$argn` holding the
    /// line and `$argi` its number, while the exit status stays 0, then `end`.
    ///
    /// The program is `Standard input code`, or under `-F` the script, which
    /// is `$argv[0]`. A script that cannot be opened is reported on stderr at
    /// its first line and ends the loop with exit status 1, as in php-cli.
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
        let mode = CliCommandMode::LineLoop { begin, each, end };
        match script {
            Some(path) => self.script_command(mode, &path),
            None => self.command(mode, true),
        }
    }

    /// Builds a `php -a` command: PHP's interactive shell, reading code from
    /// the terminal or the process's stdin, in one request. Its program is
    /// `Standard input code`, or `script`, which php-cli names but does not
    /// run. The shell exists only where
    /// [`RiphtSapi::has_interactive_shell`](crate::RiphtSapi::has_interactive_shell)
    /// says so; elsewhere the command fails with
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

    /// Builds a `php -w <path>` command: the source without comments and
    /// redundant whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] for a missing path.
    pub fn build_strip(
        self,
        path: impl AsRef<Path>,
    ) -> Result<CliCommand, CliRequestError> {
        let path = existing(path.as_ref())?;
        Ok(self.command(CliCommandMode::Strip(Some(path)), false))
    }

    /// Builds a `php -w` command that strips source from process stdin.
    #[must_use]
    pub fn build_strip_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Strip(None), false)
    }

    /// Builds a `php -s <path>` command: the source as highlighted HTML,
    /// coloured by the `highlight.*` settings.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] for a missing path.
    pub fn build_highlight(
        self,
        path: impl AsRef<Path>,
    ) -> Result<CliCommand, CliRequestError> {
        let path = existing(path.as_ref())?;
        Ok(self.command(CliCommandMode::Highlight(Some(path)), false))
    }

    /// Builds a `php -s` command that highlights source from process stdin.
    #[must_use]
    pub fn build_highlight_stdin(self) -> CliCommand {
        self.command(CliCommandMode::Highlight(None), false)
    }

    /// Builds a `php -i` command using PHP's native info printer.
    #[must_use]
    pub fn build_info(self) -> CliCommand {
        self.command(CliCommandMode::Info, false)
    }

    /// Builds a `php -v` command using PHP's own version printer.
    #[must_use]
    pub fn build_version(self) -> CliCommand {
        self.command(CliCommandMode::Version, false)
    }

    /// Builds a `php --ini` command: the configuration file path, the loaded
    /// php.ini, and the scanned directory and files.
    #[must_use]
    pub fn build_ini_config(self) -> CliCommand {
        self.command(CliCommandMode::IniConfig, false)
    }

    /// Builds a `php --ini=diff` command: every INI entry whose value differs
    /// from its built-in default. PHP 8.4 has no `--ini=diff` and keeps no
    /// built-in default per entry, so there it prints only the heading.
    #[must_use]
    pub fn build_ini_diff(self) -> CliCommand {
        self.command(CliCommandMode::IniDiff, false)
    }

    /// Builds a `php -m` command using PHP's loaded module registries.
    #[must_use]
    pub fn build_modules(self) -> CliCommand {
        self.command(CliCommandMode::Modules, false)
    }

    /// Builds a `php --ri <name>` command using PHP's native module info printer.
    #[must_use]
    pub fn build_module_info(self, name: impl Into<Vec<u8>>) -> CliCommand {
        self.command(CliCommandMode::ModuleInfo(name.into()), false)
    }

    /// A command whose program is the script at `path`, as spelled: its
    /// `PHP_SELF`, `SCRIPT_FILENAME` and `$argv[0]`, as [`build`](Self::build)
    /// names a script.
    fn script_command(self, mode: CliCommandMode, path: &Path) -> CliCommand {
        let name = path
            .to_string_lossy()
            .into_owned();
        #[cfg(unix)]
        let argv0 = {
            use std::os::unix::ffi::OsStrExt;

            path.as_os_str()
                .as_bytes()
                .to_vec()
        };
        #[cfg(not(unix))]
        let argv0 = name.clone().into_bytes();
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script(&name, &name)
            .cli_argv(std::iter::once(argv0).chain(self.argv));

        CliCommand {
            context: ExecutionContext {
                script_path: PathBuf::new(),
                server_vars: vars,
                input: self.stdin,
                env_vars: self.env_vars,
                ini_overrides: self.ini_overrides,
                log_to_stderr: true,
                router: None,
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
            },
            mode,
        }
    }

    /// Builds an [`ExecutionContext`] for running `script_path` as a CLI script.
    ///
    /// The script path is prepended as `$argv[0]` exactly as spelled (a
    /// relative path stays relative), ahead of arguments added with
    /// [`CliRequest::with_arg`].
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `script_path` does not exist.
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
            args = ?self.argv,
            "Building CLI request"
        );

        if !script_path.exists() {
            return Err(CliRequestError::ScriptNotFound(script_path));
        }

        // PHP CLI preserves the script token supplied by its caller. The resolved
        // file identity comes from the executor, but argv[0] and the CLI script
        // globals must retain relative or absolute invocation spelling.
        let script_invocation = script_path
            .to_string_lossy()
            .into_owned();
        #[cfg(unix)]
        let script_argv = {
            use std::os::unix::ffi::OsStrExt;

            script_path
                .as_os_str()
                .as_bytes()
                .to_vec()
        };
        #[cfg(not(unix))]
        let script_argv = script_invocation
            .clone()
            .into_bytes();
        let argv = std::iter::once(script_argv)
            .chain(self.argv.iter().cloned())
            .collect::<Vec<_>>();

        let mut vars = ServerVars::cli_defaults();
        vars.cli_script(&script_invocation, &script_invocation)
            .cli_argv(argv);

        Ok(ExecutionContext {
            script_path,
            server_vars: vars,
            input: self.stdin,
            env_vars: self.env_vars,
            ini_overrides: self.ini_overrides,
            log_to_stderr: true,
            router: None,
        })
    }

    /// Builds an [`ExecutionContext`] that mimics invoking the interpreter
    /// itself (as `php -v` or `php -r` would) rather than a named script:
    /// `PHP_SELF`, `SCRIPT_NAME`, `SCRIPT_FILENAME`, and `PATH_TRANSLATED` are
    /// blank and no `$argv` is synthesized. The script at `script_path` still
    /// runs, but arguments added with [`CliRequest::with_arg`] are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`CliRequestError::ScriptNotFound`] if `script_path` does not exist.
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
            .with_arg("ignored")
            .build_interpreter_probe(&script_path)
            .expect("failed to build CLI interpreter probe");

        let vars = ctx
            .server_vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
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
            .into_cstring_pairs();
        assert!(
            cstring_vars
                .cli_argv
                .is_none(),
            "interpreter probe must not synthesize PHP argv"
        );
    }

    pub(crate) fn test_cli_execution_captures_messages() {
        use crate::RiphtSapi;

        let script_path = php_script_path("error_log_test.php");

        let ctx = CliRequest::new()
            .build(&script_path)
            .expect("failed to build CLI request");

        let result = RiphtSapi::execute(ctx).expect("execution should succeed");

        assert!(
            result
                .all_messages()
                .any(|_| true),
            "CLI execution should capture error_log messages"
        );

        assert!(
            result
                .all_messages()
                .any(|m| m
                    .message
                    .contains("Test error log message")),
            "Should contain the error_log message"
        );
    }
}
