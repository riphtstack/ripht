use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::app::App;
use crate::execution::{CliRequest, ExecutionResult, Method, WebRequest};
use crate::{ExecutionError, run};

impl App {
    /// Builds a GET request to the application's front controller.
    pub fn get(&self, uri: impl Into<String>) -> AppWebRequest<'_> {
        self.request(Method::Get, uri)
    }

    /// Builds a POST request to the application's front controller.
    pub fn post(&self, uri: impl Into<String>) -> AppWebRequest<'_> {
        self.request(Method::Post, uri)
    }

    /// Builds a request to the application's front controller.
    pub fn request(&self, method: Method, uri: impl Into<String>) -> AppWebRequest<'_> {
        AppWebRequest {
            app: self,
            request: WebRequest::new(method).uri(uri),
        }
    }

    /// Builds a command for the application's console script.
    pub fn command<I, A>(&self, args: I) -> AppCommand<'_>
    where
        I: IntoIterator<Item = A>,
        A: Into<Vec<u8>>,
    {
        AppCommand {
            app: self,
            request: CliRequest::new().args(args),
        }
    }

    fn request_environment(&self, vars: &mut Vec<(String, String)>) -> Result<(), AppRequestError> {
        let Some(environment) = &self.environment else {
            return Ok(());
        };
        for entry in environment.entries() {
            let name = entry.key().as_os_str();
            let key = name
                .to_str()
                .ok_or_else(|| AppRequestError::EnvironmentKey(name.to_owned()))?;
            if vars.iter().any(|(name, _)| name == key) {
                continue;
            }
            let value = entry
                .value()
                .as_os_str()
                .to_str()
                .ok_or_else(|| AppRequestError::EnvironmentValue(key.to_owned()))?;
            vars.push((key.to_owned(), value.to_owned()));
        }

        Ok(())
    }

    fn resolve_entrypoint(
        &self,
        relative: &Path,
        directory: bool,
    ) -> Result<PathBuf, AppRequestError> {
        let path = self.root().join(relative);
        let resolved = path
            .canonicalize()
            .map_err(|source| AppRequestError::Entrypoint {
                path: path.clone(),
                source,
            })?;
        if !resolved.starts_with(self.root()) {
            return Err(AppRequestError::Entrypoint {
                path,
                source: io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "path leaves the application",
                ),
            });
        }
        if directory && !resolved.is_dir() {
            return Err(AppRequestError::Entrypoint {
                path,
                source: io::Error::new(io::ErrorKind::NotADirectory, "expected a public directory"),
            });
        }
        if !directory && !resolved.is_file() {
            return Err(AppRequestError::Entrypoint {
                path,
                source: io::Error::new(io::ErrorKind::InvalidInput, "expected a PHP script"),
            });
        }
        Ok(resolved)
    }
}

/// An HTTP request that executes an application's front controller.
pub struct AppWebRequest<'app> {
    app: &'app App,
    request: WebRequest,
}

impl AppWebRequest<'_> {
    /// Adds an HTTP header.
    pub fn header(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.header(name, value))
    }

    /// Adds HTTP headers in iteration order.
    pub fn headers<I, K, V>(self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.configure(|request| request.headers(headers))
    }

    /// Adds a cookie.
    pub fn cookie(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.cookie(name, value))
    }

    /// Adds cookies in iteration order.
    pub fn cookies<I, K, V>(self, cookies: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.configure(|request| request.cookies(cookies))
    }

    /// Sets the HTTP request body.
    pub fn body(self, body: impl Into<Vec<u8>>) -> Self {
        self.configure(|request| request.body(body))
    }

    /// Sets the HTTP Content-Type header.
    pub fn content_type(self, content_type: impl Into<String>) -> Self {
        self.configure(|request| request.content_type(content_type))
    }

    /// Sets a request environment variable.
    pub fn env(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.env(name, value))
    }

    /// Sets request environment variables.
    pub fn envs<I, K, V>(self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.configure(|request| request.envs(values))
    }

    /// Sets a PHP INI value for this request.
    pub fn ini(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.ini(name, value))
    }

    /// Sets the PHP server name.
    pub fn server_name(self, name: impl Into<String>) -> Self {
        self.configure(|request| request.server_name(name))
    }

    /// Sets whether PHP sees this request as HTTPS.
    pub fn https(self, enabled: bool) -> Self {
        self.configure(|request| request.https(enabled))
    }

    /// Configures the underlying HTTP request.
    pub fn configure(self, configure: impl FnOnce(WebRequest) -> WebRequest) -> Self {
        Self {
            request: configure(self.request),
            ..self
        }
    }

    /// Runs the front controller and buffers its response.
    pub fn send(self) -> Result<ExecutionResult, AppRequestError> {
        let (public_directory, script) = match &self.app.config {
            Some(config) => (config.public_root(), config.front_controller()),
            None => self.app.web().map_or(
                (Path::new("public"), Path::new("public/index.php")),
                |web| {
                    (
                        web.public_root().declared(),
                        web.front_controller().declared(),
                    )
                },
            ),
        };
        let script = self.app.resolve_entrypoint(script, false)?;
        let public_directory = self.app.resolve_entrypoint(public_directory, true)?;
        let mut context = self
            .request
            .document_root(public_directory)
            .build(script)
            .map_err(AppRequestError::Web)?;
        self.app.request_environment(&mut context.env_vars)?;
        run(context).map_err(AppRequestError::Execution)
    }
}

/// A command that executes an application's console script within PHP.
pub struct AppCommand<'app> {
    app: &'app App,
    request: CliRequest,
}

impl AppCommand<'_> {
    /// Sets the bytes read from `php://input`.
    pub fn input(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.request = self.request.input(input);
        self
    }

    /// Sets a command environment variable.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.request = self.request.env(name, value);
        self
    }

    /// Sets command environment variables.
    pub fn envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.request = self.request.envs(values);
        self
    }

    /// Sets a PHP INI value for this command.
    pub fn ini(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.request = self.request.ini(name, value);
        self
    }

    /// Runs the console script and buffers its output.
    pub fn output(self) -> Result<ExecutionResult, AppRequestError> {
        let console = self
            .app
            .console()
            .ok_or_else(|| AppRequestError::MissingConsole(self.app.root().to_owned()))?;
        let script = self
            .app
            .resolve_entrypoint(console.script().declared(), false)?;
        let mut context = self.request.build(script).map_err(AppRequestError::Cli)?;
        self.app.request_environment(&mut context.env_vars)?;
        run(context).map_err(AppRequestError::Execution)
    }
}

/// A PHP application request that could not be built or executed.
#[derive(Debug)]
#[non_exhaustive]
pub enum AppRequestError {
    /// An entrypoint or its public directory could not be resolved.
    Entrypoint {
        /// The requested application path.
        path: PathBuf,
        /// The path error.
        source: io::Error,
    },
    /// No console script was discovered in the application.
    MissingConsole(PathBuf),
    /// An application environment name cannot be represented by the SAPI.
    EnvironmentKey(OsString),
    /// The named application environment value cannot be represented by the SAPI.
    EnvironmentValue(String),
    /// The web request could not be built.
    Web(crate::execution::WebRequestError),
    /// The CLI request could not be built.
    Cli(crate::execution::CliRequestError),
    /// PHP could not run the request.
    Execution(ExecutionError),
}

impl fmt::Display for AppRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entrypoint { path, source } => write!(f, "{}: {source}", path.display()),
            Self::MissingConsole(root) => {
                write!(f, "no PHP console script found in {}", root.display())
            }
            Self::EnvironmentKey(key) => {
                write!(f, "PHP requires a UTF-8 environment name: {key:?}")
            }
            Self::EnvironmentValue(key) => write!(f, "PHP requires a UTF-8 value for {key}"),
            Self::Web(error) => error.fmt(f),
            Self::Cli(error) => error.fmt(f),
            Self::Execution(error) => error.fmt(f),
        }
    }
}

impl Error for AppRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Entrypoint { source, .. } => Some(source),
            Self::Web(error) => Some(error),
            Self::Cli(error) => Some(error),
            Self::Execution(error) => Some(error),
            Self::MissingConsole(_) | Self::EnvironmentKey(_) | Self::EnvironmentValue(_) => None,
        }
    }
}
