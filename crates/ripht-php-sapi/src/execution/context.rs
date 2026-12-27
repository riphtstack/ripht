use std::ffi::CString;
use std::fmt;
use std::path::PathBuf;

use crate::ExecutionError;
use crate::sapi::{RequestCStrings, ServerVars, path_bytes};

/// All inputs needed to run a single PHP script request.
///
/// Most callers build one with [`WebRequest`](crate::WebRequest) or
/// [`CliRequest`](crate::CliRequest). You can also construct one directly with
/// [`ExecutionContext::script`] and chain [`var`](Self::var),
/// [`input`](Self::input), [`env`](Self::env), and [`ini`](Self::ini):
///
/// ```
/// use ripht_php_sapi::ExecutionContext;
///
/// let ctx = ExecutionContext::script("index.php")
///     .var("REQUEST_METHOD", "GET")
///     .env("APP_ENV", "testing")
///     .ini("display_errors", "0");
///
/// assert_eq!(ctx.script_path.to_str(), Some("index.php"));
/// ```
///
/// Server variables are stored in an internal representation; read them with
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
    /// Raw request body bytes that PHP reads from `php://input` (and parses
    /// into `$_POST` for form or multipart content types).
    pub input: Vec<u8>,
    /// Path to the PHP script to execute.
    pub script_path: PathBuf,
    /// CGI-style server variables backing `$_SERVER`.
    pub(crate) server_vars: ServerVars,
    /// Environment variables exposed to PHP via `getenv()` and `$_ENV`.
    ///
    /// A NUL byte in a name or value rejects the request with
    /// [`ExecutionError::InvalidEnvironmentVariable`].
    pub env_vars: Vec<(String, String)>,
    /// Per-request `php.ini` overrides applied after PHP starts the request
    /// and restored when it ends.
    ///
    /// If PHP refuses an override (unknown key or non-changeable setting), the
    /// request fails with [`ExecutionError::IniOverrideFailed`]. A NUL byte in
    /// a key or value fails with [`ExecutionError::InvalidIniOverride`].
    ///
    /// Settings consumed during engine startup (`output_buffering`,
    /// `variables_order`, `request_order`, `session.auto_start`, and similar)
    /// must be set in [`SapiConfig`](crate::SapiConfig) instead.
    pub ini_overrides: Vec<(String, String)>,
    /// Mirror PHP diagnostic messages to the host process's stderr in addition
    /// to capturing them in [`ExecutionResult::messages`](crate::ExecutionResult::messages).
    ///
    /// [`CliRequest`](crate::CliRequest) sets this to `true`;
    /// [`WebRequest`](crate::WebRequest) sets it to `false`.
    pub log_to_stderr: bool,
    /// Optional router script run before `script_path`, matching `php -S ADDR ROUTER`.
    pub router: Option<ScriptRouter>,
    /// Per-request function trace selection that temporarily overrides the
    /// engine's global trace patterns for this request only.
    ///
    /// The engine must have been started with
    /// [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing)
    /// enabled. When the request finishes, the engine's prior patterns and
    /// enabled state are restored (any trace setting changed through
    /// [`Engine`](crate::Engine) while this request ran takes effect once it
    /// ends). A malformed selection rejects the request with
    /// [`ExecutionError::Trace`] without altering the engine's patterns.
    pub trace_patterns: Option<crate::TracePatterns>,
}

/// A router script run ahead of the target script, matching PHP's built-in
/// development server (`php -S ADDR ROUTER`).
///
/// The router runs as the primary script. Returning `false` declines the
/// request and sets
/// [`ExecutionResult::router_declined`](crate::ExecutionResult::router_declined).
/// When [`then_script`](Self::then_script) is `true`, [`ExecutionContext::script_path`]
/// then runs in the same PHP request (keeping any state the router left
/// behind); when `false`, the host handles the request itself (for example,
/// serving a static file). Any other return value, including `exit()`, means
/// the router handled the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRouter {
    /// Path to the router PHP script.
    pub script: PathBuf,
    /// When `true`, execute [`ExecutionContext::script_path`] if the router
    /// returns `false`; when `false`, leave the declined request to the host.
    pub then_script: bool,
}

impl ExecutionContext {
    /// Creates an empty execution context targeting `path`.
    ///
    /// Does not check whether `path` exists on disk; [`Engine::execute`](crate::Engine::execute)
    /// checks existence after starting the engine. Use
    /// [`WebRequest::build`](crate::WebRequest::build) or
    /// [`CliRequest::build`](crate::CliRequest::build) to validate the script
    /// path up front and populate standard `$_SERVER` defaults.
    pub fn script(path: impl Into<PathBuf>) -> Self {
        Self {
            input: Vec::new(),
            script_path: path.into(),
            server_vars: ServerVars::new(),
            env_vars: Vec::new(),
            ini_overrides: Vec::new(),
            log_to_stderr: false,
            router: None,
            trace_patterns: None,
        }
    }

    /// Sets one `$_SERVER` entry.
    ///
    /// Accepts strings or raw byte slices (PHP strings are arbitrary bytes, so
    /// embedded NUL bytes are allowed in ordinary values). A NUL byte in `key`,
    /// or in `REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE`, or
    /// `HTTP_COOKIE` (which PHP reads as C strings), fails the request with
    /// [`ExecutionError::InvalidServerVariable`].
    pub fn var(
        mut self,
        key: impl Into<String>,
        value: impl AsRef<[u8]>,
    ) -> Self {
        self.server_vars
            .set(key, value.as_ref());
        self
    }

    /// Removes `key` from `$_SERVER`.
    ///
    /// Request metadata PHP derives from SAPI fields still applies — for
    /// example, removing `QUERY_STRING` from `$_SERVER` does not stop PHP from
    /// populating `$_GET` from the request's query string.
    pub fn without_var(mut self, key: &str) -> Self {
        self.server_vars.remove(key);
        self
    }

    /// Sets multiple `$_SERVER` entries at once. See [`var`](Self::var).
    pub fn vars<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: AsRef<[u8]>,
    {
        self.server_vars.extend(iter);
        self
    }

    /// Iterates over configured `$_SERVER` entries in insertion order as
    /// `(key, raw_bytes)` pairs.
    pub fn server_vars(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.server_vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_slice()))
    }

    /// Sets the raw request body bytes exposed through `php://input`.
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = bytes.into();
        self
    }

    /// Adds one environment variable exposed to PHP via `getenv()` and `$_ENV`.
    /// See [`env_vars`](Self::env_vars).
    pub fn env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));
        self
    }

    /// Adds multiple environment variables at once. See [`env`](Self::env).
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

    /// Adds a per-request `php.ini` override. See
    /// [`ini_overrides`](Self::ini_overrides) for which settings can change
    /// per request.
    pub fn ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));
        self
    }

    /// The server variables, environment variables and INI overrides as PHP
    /// takes them, leaving none here.
    ///
    /// # Errors
    ///
    /// [`ExecutionError::InvalidServerVariable`],
    /// [`ExecutionError::InvalidEnvironmentVariable`] or
    /// [`ExecutionError::InvalidIniOverride`] for a NUL byte PHP would read as
    /// the end of a C string.
    pub(crate) fn take_request_strings(
        &mut self,
    ) -> Result<RequestCStrings, ExecutionError> {
        Ok(RequestCStrings {
            vars: std::mem::take(&mut self.server_vars).into_cstring_pairs()?,
            env_vars: c_string_pairs(
                std::mem::take(&mut self.env_vars),
                |name| ExecutionError::InvalidEnvironmentVariable { name },
            )?,
            ini_overrides: c_string_pairs(
                std::mem::take(&mut self.ini_overrides),
                |key| ExecutionError::InvalidIniOverride { key },
            )?,
        })
    }

    /// Converts [`script_path`](Self::script_path) into a nul-terminated
    /// [`CString`] for PHP's file loader.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError::InvalidPath`] if the path contains a NUL byte.
    pub fn path_as_cstring(&self) -> Result<CString, ExecutionError> {
        CString::new(path_bytes(&self.script_path)).map_err(|_| {
            ExecutionError::InvalidPath("Path contains null byte".to_string())
        })
    }
}

/// Each name and value as a C string; `refused` names the first pair holding
/// a NUL byte.
fn c_string_pairs(
    pairs: Vec<(String, String)>,
    refused: fn(String) -> ExecutionError,
) -> Result<Vec<(CString, CString)>, ExecutionError> {
    pairs
        .into_iter()
        .map(|(name, value)| {
            let name = CString::new(name).map_err(|error| {
                refused(String::from_utf8_lossy(&error.into_vec()).into_owned())
            })?;
            let value = CString::new(value).map_err(|_| {
                refused(
                    name.to_string_lossy()
                        .into_owned(),
                )
            })?;
            Ok((name, value))
        })
        .collect()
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
    fn display_shows_sixty_characters_whole_and_cuts_sixty_one() {
        let shown = |length: usize| {
            ExecutionContext::script("index.php")
                .var("V", "a".repeat(length))
                .to_string()
        };

        assert!(
            shown(60).contains(&format!("V = \"{}\"", "a".repeat(60))),
            "{}",
            shown(60)
        );
        assert!(
            shown(61).contains(&format!("V = \"{}...\"", "a".repeat(57))),
            "{}",
            shown(61)
        );
    }

    #[test]
    fn display_lists_fifteen_variables_and_counts_the_rest() {
        let shown = |count: usize| {
            ExecutionContext::script("index.php")
                .vars((0..count).map(|index| (format!("V{index}"), "v")))
                .to_string()
        };

        assert!(!shown(15).contains("more)"), "{}", shown(15));
        assert!(shown(16).contains("... (1 more)"), "{}", shown(16));
        assert!(!shown(16).contains("V15"), "{}", shown(16));
    }

    #[test]
    fn display_keeps_tab_and_newline_and_escapes_other_control_bytes() {
        let shown = ExecutionContext::script("index.php")
            .var("V", "a\tb\nc\rd")
            .to_string();

        assert!(shown.contains("V = \"a\tb\nc\\x0dd\""), "{shown}");
    }

    #[test]
    fn a_server_variable_value_is_any_string_or_byte_slice() {
        let owned = String::from("v");
        let bytes = b"v".to_vec();
        let context = ExecutionContext::script("index.php")
            .var("STR", "v")
            .var("STRING", owned.clone())
            .var("STRING_REF", &owned)
            .var("BYTES", b"v")
            .var("VEC", bytes)
            .var("SLICE", &b"v"[..])
            .vars([("PAIR", &owned)]);

        assert_eq!(context.server_vars().count(), 7);
        assert!(
            context
                .server_vars()
                .all(|(_, value)| value == b"v")
        );
    }

    #[test]
    fn server_vars_reads_back_each_value_as_bytes() {
        let context = ExecutionContext::script("index.php")
            .var("NAME", b"run\xff.php")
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
            .var("NAME", b"run\xff.php")
            .to_string();

        assert!(shown.contains("NAME = \"run\u{fffd}.php\""), "{shown}");
    }
}
