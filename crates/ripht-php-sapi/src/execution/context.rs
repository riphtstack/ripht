use std::ffi::CString;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fmt;
#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
use std::path::{Path, PathBuf};

use crate::ExecutionError;
use crate::sapi::{
    RequestCStrings, ServerVars, c_path, path_from_bytes, php_path,
};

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
///
/// Its [`fmt::Debug`] output holds variable names and the input's length, never
/// their values.
#[derive(Clone)]
pub struct ExecutionContext {
    /// Raw request body bytes that PHP reads from `php://input` (and parses
    /// into `$_POST` for form or multipart content types).
    pub input: Vec<u8>,
    /// Path to the PHP script to execute.
    pub script_path: PathBuf,
    /// CGI-style server variables backing `$_SERVER`.
    pub(crate) server_vars: ServerVars,
    /// Environment variables that PHP reads with `getenv('NAME')`. `$_ENV` and
    /// `getenv()` without a name do not list them.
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
/// [`ExecutionResult::is_router_declined`](crate::ExecutionResult::is_router_declined).
/// When [`runs_script_on_decline`](Self::runs_script_on_decline) is `true`, [`ExecutionContext::script_path`]
/// then runs in the same PHP request (keeping any state the router left
/// behind); when `false`, the host handles the request itself (for example,
/// serving a static file). Any other return value, including `exit()`, means
/// the router handled the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRouter {
    /// Path to the router PHP script, which runs in the process's current
    /// directory.
    pub script: PathBuf,
    /// When `true`, execute [`ExecutionContext::script_path`] if the router
    /// returns `false`; when `false`, leave the declined request to the host.
    pub runs_script_on_decline: bool,
}

impl ExecutionContext {
    /// Creates an empty execution context targeting `path`.
    ///
    /// Does not check whether `path` exists on disk; [`Engine::execute`](crate::Engine::execute)
    /// checks existence after starting the engine. Use
    /// [`WebRequest::build`](crate::WebRequest::build) or
    /// [`CliRequest::build`](crate::CliRequest::build) to validate the script
    /// path up front and populate standard `$_SERVER` defaults.
    #[must_use]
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
    /// or in `REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE`, `HTTP_COOKIE`, or
    /// a web request's `HTTP_AUTHORIZATION` (which PHP reads as C strings),
    /// fails the request with [`ExecutionError::InvalidServerVariable`].
    #[must_use]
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
    #[must_use]
    pub fn without_var(mut self, key: &str) -> Self {
        self.server_vars.remove(key);
        self
    }

    /// Sets multiple `$_SERVER` entries at once. See [`var`](Self::var).
    #[must_use]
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
    #[must_use]
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = bytes.into();
        self
    }

    /// Adds one environment variable. See [`env_vars`](Self::env_vars).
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

    /// Adds multiple environment variables at once. See [`env`](Self::env).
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

    /// Adds a per-request `php.ini` override. See
    /// [`ini_overrides`](Self::ini_overrides) for which settings can change
    /// per request.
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

    /// The script's translated path, and the server variables, environment
    /// variables and INI overrides as PHP takes them, leaving none here.
    ///
    /// # Errors
    ///
    /// [`ExecutionError::InvalidPath`],
    /// [`ExecutionError::InvalidServerVariable`],
    /// [`ExecutionError::InvalidEnvironmentVariable`] or
    /// [`ExecutionError::InvalidIniOverride`] for a NUL byte PHP would read as
    /// the end of a C string.
    pub(crate) fn take_request_strings(
        &mut self,
    ) -> Result<RequestCStrings, ExecutionError> {
        Ok(RequestCStrings {
            path_translated: self.path_translated()?,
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

    pub(crate) fn primary_script(
        &self,
    ) -> Result<PrimaryScript, ExecutionError> {
        let absolute = if self.server_vars.is_cli() {
            None
        } else {
            self.absolute_script_path()
        };

        Ok(PrimaryScript {
            path: c_path(
                absolute
                    .as_deref()
                    .unwrap_or(&self.script_path),
            )?,
            directory: absolute
                .as_deref()
                .and_then(Path::parent)
                .map(|directory| php_path(directory).into_owned()),
        })
    }

    /// `None` when only a relative path leads to the script: an absolute one
    /// can be too long, or pass a directory the process may not enter.
    fn absolute_script_path(&self) -> Option<PathBuf> {
        let absolute = std::path::absolute(&self.script_path).ok()?;

        (self.script_path.is_absolute() || absolute.exists())
            .then_some(absolute)
    }

    /// The file PHP reads the script's facts from: a web request's
    /// `SCRIPT_FILENAME`, as in PHP-FPM, else the script's real path, as in
    /// php-cli. Empty for a command that runs no file.
    fn path_translated(&self) -> Result<CString, ExecutionError> {
        match self.server_vars.web_script() {
            Some(path) => c_path(&path_from_bytes(path)),
            None => c_path(
                &dunce::canonicalize(&self.script_path)
                    .unwrap_or_else(|_| self.script_path.clone()),
            ),
        }
    }
}

/// The script a request runs.
pub(crate) struct PrimaryScript {
    /// The path PHP opens.
    pub(crate) path: CString,
    /// The directory a web request runs it in; `None` for the process's own.
    pub(crate) directory: Option<PathBuf>,
}

#[cfg(unix)]
impl PrimaryScript {
    /// Opens a command's script that is a pipe, a socket or a character device,
    /// as `/dev/stdin` can be: PHP opens only regular files by their path, and
    /// php-cli opens every script itself. Null for any other script, and for
    /// one that does not open.
    pub(crate) fn open_special_file(&self) -> *mut libc::FILE {
        let path = Path::new(OsStr::from_bytes(self.path.to_bytes()));
        let is_special = std::fs::metadata(path).is_ok_and(|file| {
            let kind = file.file_type();
            kind.is_fifo() || kind.is_socket() || kind.is_char_device()
        });
        if self.directory.is_some() || !is_special {
            return std::ptr::null_mut();
        }
        // SAFETY: Both strings are NUL-terminated and outlive the call. The
        // caller hands the stream to PHP, which closes it.
        unsafe { libc::fopen(self.path.as_ptr(), c"rb".as_ptr()) }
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

impl fmt::Debug for ExecutionContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let server_vars = self
            .server_vars()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();

        formatter
            .debug_struct("ExecutionContext")
            .field("script_path", &self.script_path)
            .field("server_vars", &server_vars)
            .field("input_len", &self.input.len())
            .field("env_vars", &names(&self.env_vars))
            .field("ini_overrides", &names(&self.ini_overrides))
            .field("log_to_stderr", &self.log_to_stderr)
            .field("router", &self.router)
            .field("trace_patterns", &self.trace_patterns)
            .finish()
    }
}

/// The name in each `(name, value)` pair, for debug output.
pub(crate) fn names<V>(pairs: &[(String, V)]) -> Vec<&str> {
    pairs
        .iter()
        .map(|(name, _)| name.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_names_request_data_without_its_values() {
        let context = ExecutionContext::script("index.php")
            .var("HTTP_COOKIE", "sid=abc")
            .input("password=abc")
            .env("APP_KEY", "abc")
            .ini("session.save_path", "tcp://cache?auth=abc");

        assert_eq!(
            format!("{context:?}"),
            r#"ExecutionContext { script_path: "index.php", server_vars: ["HTTP_COOKIE"], input_len: 12, env_vars: ["APP_KEY"], ini_overrides: ["session.save_path"], log_to_stderr: false, router: None, trace_patterns: None }"#
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_script_on_a_network_share_runs_in_a_directory_php_can_read() {
        let script = ExecutionContext::script(r"\\?\UNC\files\app\index.php")
            .primary_script()
            .expect("the script");

        assert_eq!(script.path.as_bytes(), br"\\files\app\index.php");
        assert_eq!(
            script.directory.as_deref(),
            Some(Path::new(r"\\files\app"))
        );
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
}
