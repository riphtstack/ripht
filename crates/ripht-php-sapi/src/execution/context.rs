use std::ffi::CString;
use std::fmt;
use std::path::PathBuf;

use crate::ExecutionError;
use crate::sapi::{ServerVars, path_bytes};

/// Parameters for PHP script execution.
///
/// Use the builder methods to configure the script path, server variables,
/// POST body, environment variables, and INI overrides.
///
/// The server-variable representation is private; read it through
/// [`ExecutionContext::server_vars`].
///
/// ```compile_fail
/// use ripht_php_sapi::ExecutionContext;
///
/// let context = ExecutionContext::script("index.php");
/// let _ = &context.server_vars;
/// ```
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    /// Raw request body PHP reads through `php://input` (and parses into
    /// `$_POST` for form/multipart content types).
    pub input: Vec<u8>,
    /// The script to execute.
    pub script_path: PathBuf,
    /// CGI-style server variables backing `$_SERVER` (internal
    /// representation; use the builders or request adapters to set them).
    pub(crate) server_vars: ServerVars,
    /// Environment variables visible to the script via `getenv()`/`$_ENV`.
    pub env_vars: Vec<(String, String)>,
    /// Per-request INI overrides, applied after request startup and
    /// restored afterwards. A failed override fails the request.
    ///
    /// Startup-consumed settings (`output_buffering`, `variables_order`,
    /// `request_order`, `session.auto_start`, ...) cannot take effect
    /// here — set those through
    /// [`SapiConfig`](crate::SapiConfig) at engine startup instead.
    pub ini_overrides: Vec<(String, String)>,
    /// Mirror PHP diagnostics to the host's stderr (CLI requests default
    /// `true`, web requests `false`).
    pub log_to_stderr: bool,
    /// A router script that runs first, as php's development server runs
    /// its router (`php -S ADDR ROUTER`).
    pub router: Option<ScriptRouter>,
}

/// php's development-server router for one request.
///
/// The router runs as the primary script. Returning `false` declines the
/// request: [`ExecutionResult::router_declined`](crate::ExecutionResult::router_declined)
/// reports it, and when [`then_script`](Self::then_script) is set the
/// context's script runs next in the same request, seeing what the router
/// left behind, as php runs a PHP target. Any other outcome, `exit()`
/// included, handles the request.
///
/// A closed set: the script and the decline fallback are php's whole router contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRouter {
    /// The router script.
    pub script: PathBuf,
    /// Run the context's script when the router declines; leave it to the
    /// host (to serve a static file, say) otherwise.
    pub then_script: bool,
}

impl ExecutionContext {
    /// Starts a context for `path` with empty inputs.
    ///
    /// This constructor does not access the filesystem. Direct execution
    /// starts the engine on demand before it checks whether `path` exists;
    /// [`WebRequest::build`](crate::WebRequest::build) and
    /// [`CliRequest::build`](crate::CliRequest::build) reject a missing script
    /// while building the context instead.
    pub fn script(path: impl Into<PathBuf>) -> Self {
        Self {
            input: Vec::new(),
            script_path: path.into(),
            server_vars: ServerVars::new(),
            env_vars: Vec::new(),
            ini_overrides: Vec::new(),
            log_to_stderr: false,
            router: None,
        }
    }

    /// Sets one server variable (a `$_SERVER` key). The value is bytes, as
    /// PHP's are; `&str` and `String` satisfy the bound.
    pub fn var(
        mut self,
        key: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> Self {
        self.server_vars
            .set(key, value);
        self
    }

    /// Leaves server variable `key` out of `$_SERVER`. The request still
    /// reads its own facts: without `QUERY_STRING`, `$_GET` is parsed as
    /// before.
    pub fn without_var(mut self, key: &str) -> Self {
        self.server_vars.remove(key);
        self
    }

    /// Sets many server variables at once.
    pub fn vars<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<Vec<u8>>,
    {
        self.server_vars.extend(iter);
        self
    }

    /// Returns the configured `$_SERVER` keys and values in insertion order.
    /// Values are bytes: a file name need not be UTF-8.
    pub fn server_vars(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.server_vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_slice()))
    }

    /// Sets the raw request body.
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = bytes.into();
        self
    }

    /// Sets one environment variable for the script.
    pub fn env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));
        self
    }

    /// Sets many environment variables at once.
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

    /// Adds a per-request INI override — see
    /// [`ini_overrides`](Self::ini_overrides) for what can and cannot
    /// change per request.
    pub fn ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));
        self
    }

    /// The script path as a C string.
    ///
    /// # Errors
    ///
    /// [`ExecutionError::InvalidPath`](crate::ExecutionError::InvalidPath)
    /// when the path contains a null byte.
    pub fn path_as_cstring(&self) -> Result<CString, ExecutionError> {
        CString::new(path_bytes(&self.script_path)).map_err(|_| {
            ExecutionError::InvalidPath("Path contains null byte".to_string())
        })
    }
}

impl fmt::Display for ExecutionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "ExecutionContext {{")?;
        writeln!(f, "  script: {}", self.script_path.display())?;

        let var_count = self.server_vars.len();
        if var_count == 0 {
            writeln!(f, "  server_vars: []")?;
        } else {
            writeln!(f, "  server_vars: [")?;

            let display_count = var_count.min(15);
            for (key, value) in self
                .server_vars
                .iter()
                .take(display_count)
            {
                let escaped_value =
                    escape_control_chars(&String::from_utf8_lossy(value));
                let truncated = if escaped_value
                    .chars()
                    .nth(60)
                    .is_some()
                {
                    format!(
                        "{}...",
                        escaped_value
                            .chars()
                            .take(57)
                            .collect::<String>()
                    )
                } else {
                    escaped_value
                };
                writeln!(f, "    {} = \"{}\"", key, truncated)?;
            }

            if var_count > display_count {
                writeln!(f, "    ... ({} more)", var_count - display_count)?;
            }
            writeln!(f, "  ]")?;
        }

        writeln!(f, "  input: {} bytes", self.input.len())?;
        write!(f, "}}")
    }
}

fn escape_control_chars(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() && c != '\t' && c != '\n' {
            result.push_str(&format!("\\x{:02x}", c as u32));
        } else {
            result.push(c);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_truncates_a_long_value_on_a_character_boundary() {
        let value = format!("{}{}", "a".repeat(56), "é".repeat(8));
        let shown = ExecutionContext::script("index.php")
            .var("LONG", value)
            .to_string();

        assert!(
            shown.contains(&format!("LONG = \"{}é...\"", "a".repeat(56))),
            "{shown}"
        );
    }

    #[test]
    fn server_vars_reads_back_each_value_as_bytes() {
        let context = ExecutionContext::script("index.php")
            .var("NAME", b"run\xff.php".to_vec())
            .var("MODE", "cli");

        assert_eq!(
            context
                .server_vars()
                .collect::<Vec<_>>(),
            [("NAME", b"run\xff.php".as_slice()), ("MODE", b"cli")]
        );
    }

    #[test]
    fn display_shows_bytes_that_are_not_utf8_as_replacements() {
        let shown = ExecutionContext::script("index.php")
            .var("NAME", b"run\xff.php".to_vec())
            .to_string();

        assert!(shown.contains("NAME = \"run\u{fffd}.php\""), "{shown}");
    }
}
