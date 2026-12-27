use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::Engine;
use crate::advanced::execution::SapiConfig;
use crate::app::App;
use crate::app::php_ini::{self, PhpIniEntry};
use crate::execution::{
    CliRequest, ExecutionContext, ExecutionResult, Method, TraceError, WebRequest,
};
use crate::run;

/// The process has one PHP engine; this mirrors what it was configured with at
/// an app's first request, which every later one needs.
static ENGINE_SETUP: Mutex<Option<EngineSetup>> = Mutex::new(None);

struct EngineSetup {
    ini: Vec<PhpIniEntry>,
    #[cfg(feature = "transform")]
    transforms: Vec<String>,
}

impl EngineSetup {
    fn ensure_same(&self, engine: &Self) -> crate::Result<()> {
        if let Some(directive) = php_ini::first_difference(&self.ini, &engine.ini) {
            return Err(AppRequestError::PhpIniConflict {
                directive: directive.to_owned(),
            }
            .into());
        }
        #[cfg(feature = "transform")]
        if self.transforms != engine.transforms {
            return Err(crate::TransformError::DifferentTransforms {
                engine: engine.transforms.clone(),
                app: self.transforms.clone(),
            }
            .into());
        }
        Ok(())
    }
}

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

    pub(crate) fn request_env_vars(
        &self,
        vars: &mut Vec<(String, String)>,
    ) -> Result<(), AppRequestError> {
        let Some(env_vars) = &self.env_vars else {
            return Ok(());
        };
        for entry in env_vars.entries() {
            let name = entry.key().as_os_str();
            let key = name
                .to_str()
                .ok_or_else(|| AppRequestError::EnvVarKey(name.to_owned()))?;
            if vars.iter().any(|(name, _)| name == key) {
                continue;
            }
            let value = entry
                .value()
                .as_os_str()
                .to_str()
                .ok_or_else(|| AppRequestError::EnvVarValue(key.to_owned()))?;
            vars.push((key.to_owned(), value.to_owned()));
        }

        Ok(())
    }

    /// Runs one request with the application's INI entries, transforms, Rust
    /// functions and classes, and trace selection.
    fn execute(&self, mut context: ExecutionContext) -> crate::Result<ExecutionResult> {
        #[cfg(feature = "serve")]
        if self.needs_linked_extensions() {
            return Err(AppRequestError::ExtensionsNeedServe.into());
        }
        self.configure_engine()?;
        if let Some(patterns) = &self.trace {
            context.trace_patterns = Some(patterns.clone());
        }
        run(context)
    }

    /// Configures PHP with this application's INI entries, transforms, Rust
    /// functions and classes, and tracer at its first request in the process; at
    /// a later one, requires the INI entries and transforms PHP was configured
    /// with.
    fn configure_engine(&self) -> crate::Result<()> {
        let setup = EngineSetup {
            ini: php_ini::entries(self.config.as_ref(), &self.php_ini),
            #[cfg(feature = "transform")]
            transforms: crate::transform::identities(&self.transforms),
        };
        let mut applied = ENGINE_SETUP.lock().unwrap_or_else(PoisonError::into_inner);
        let config = match applied.as_ref() {
            None => self.engine_config(&setup.ini),
            Some(applied) => {
                setup.ensure_same(applied)?;
                None
            }
        };
        match &self.trace {
            Some(_) => self.start_tracing(config)?,
            #[cfg(feature = "native-functions")]
            None => crate::php_function::configure(&self.functions, &self.classes, config)?,
            #[cfg(not(feature = "native-functions"))]
            None => {
                if let Some(config) = config {
                    Engine::configure(config)?;
                }
            }
        }
        let ini = &applied.insert(setup).ini;
        if !ini.is_empty() {
            Engine::start()?;
            php_ini::check_known(ini)?;
        }
        Ok(())
    }

    /// PHP's configuration with `ini` and this application's transforms, or
    /// `None` when it has neither.
    fn engine_config(&self, ini: &[PhpIniEntry]) -> Option<SapiConfig> {
        let configures = !ini.is_empty();
        #[cfg(feature = "transform")]
        let configures = configures || !self.transforms.is_empty();
        configures.then(|| self.with_transforms(php_ini::apply(SapiConfig::new(), ini)))
    }

    /// `config` with this application's transforms.
    pub(crate) fn with_transforms(&self, config: SapiConfig) -> SapiConfig {
        #[cfg(feature = "transform")]
        let config = crate::transform::apply(config, &self.transforms);
        config
    }

    /// Starts PHP with the tracer registered, together with `config` and this
    /// application's Rust functions and classes when it has any.
    fn start_tracing(&self, config: Option<SapiConfig>) -> crate::Result<()> {
        let required = config.is_some();
        let tracing = config.unwrap_or_default().function_tracing(true);
        #[cfg(feature = "native-functions")]
        let tracing = if self.functions.is_empty() && self.classes.is_empty() {
            crate::php_function::configure(&[], &[], None)?;
            Some(tracing)
        } else {
            crate::php_function::configure(&self.functions, &self.classes, Some(tracing))?;
            None
        };
        #[cfg(not(feature = "native-functions"))]
        let tracing = Some(tracing);
        if let Some(tracing) = tracing {
            // An engine configured or started earlier keeps its configuration;
            // the capability check below decides whether it can trace. The
            // app's INI entries and transforms cannot apply to it.
            match Engine::configure(tracing) {
                Err(error) if required => return Err(error.into()),
                _ => {}
            }
        }
        Engine::start()?;
        if Engine::trace_capability() {
            Ok(())
        } else {
            Err(TraceError::NotRegistered.into())
        }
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
        // PHP cannot open a `\\?\` verbatim path.
        #[cfg(windows)]
        let resolved = dunce::simplified(&resolved).to_path_buf();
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
    pub fn send(self) -> crate::Result<ExecutionResult> {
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
        self.app.request_env_vars(&mut context.env_vars)?;
        self.app.execute(context)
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
    pub fn output(self) -> crate::Result<ExecutionResult> {
        let console = self
            .app
            .console()
            .ok_or_else(|| AppRequestError::MissingConsole(self.app.root().to_owned()))?;
        let script = self
            .app
            .resolve_entrypoint(console.script().declared(), false)?;
        let mut context = self.request.build(script).map_err(AppRequestError::Cli)?;
        self.app.request_env_vars(&mut context.env_vars)?;
        self.app.execute(context)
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
    EnvVarKey(OsString),
    /// The named application environment value cannot be represented by the SAPI.
    EnvVarValue(String),
    /// The web request could not be built.
    Web(crate::execution::WebRequestError),
    /// The CLI request could not be built.
    Cli(crate::execution::CliRequestError),
    /// The application has extensions, which apply to `App::serve` only.
    #[cfg(feature = "serve")]
    ExtensionsNeedServe,
    /// PHP does not know an engine-start INI directive.
    UnknownIniDirective {
        /// The directive.
        directive: String,
        /// The setting that named it, such as `ripht.toml line 4` or `Rust override`.
        origin: String,
    },
    /// PHP in this process was configured at an earlier app request with other
    /// engine-start INI entries.
    PhpIniConflict {
        /// The first directive whose entry differs.
        directive: String,
    },
}

impl fmt::Display for AppRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entrypoint { path, source } => write!(f, "{}: {source}", path.display()),
            Self::MissingConsole(root) => {
                write!(f, "no PHP console script found in {}", root.display())
            }
            Self::EnvVarKey(key) => {
                write!(f, "PHP requires a UTF-8 environment name: {key:?}")
            }
            Self::EnvVarValue(key) => write!(f, "PHP requires a UTF-8 value for {key}"),
            Self::Web(error) => error.fmt(f),
            Self::Cli(error) => error.fmt(f),
            #[cfg(feature = "serve")]
            Self::ExtensionsNeedServe => f.write_str(
                "App::extensions applies to App::serve; call send() or output() on an App without extensions",
            ),
            Self::UnknownIniDirective { directive, origin } => {
                write!(f, "PHP does not know the INI directive {directive:?} from {origin}")
            }
            Self::PhpIniConflict { directive } => write!(
                f,
                "PHP in this process was configured with other INI entries than this app's [php.ini] and App::php_ini, starting at {directive:?}; run apps with different entries in separate processes",
            ),
        }
    }
}

impl Error for AppRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Entrypoint { source, .. } => Some(source),
            Self::Web(error) => Some(error),
            Self::Cli(error) => Some(error),
            Self::MissingConsole(_)
            | Self::EnvVarKey(_)
            | Self::EnvVarValue(_)
            | Self::UnknownIniDirective { .. }
            | Self::PhpIniConflict { .. } => None,
            #[cfg(feature = "serve")]
            Self::ExtensionsNeedServe => None,
        }
    }
}
