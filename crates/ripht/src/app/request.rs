use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::Engine;
use crate::advanced::execution::{SapiConfig, SapiError};
use crate::app::App;
use crate::app::php_ini::{self, PhpIniEntry};
use crate::execution::{
    CliRequest, ExecutionContext, ExecutionResult, Method, TraceError, WebRequest,
};
use crate::run;
#[cfg(feature = "serve")]
use crate::serve::ApplicationWorkerBootstrapError;

/// The process has one PHP engine; this mirrors what an app's first request or
/// a linked worker configured it with, which every later request needs.
static ENGINE_SETUP: Mutex<Option<EngineSetup>> = Mutex::new(None);

struct EngineSetup {
    ini: Vec<PhpIniEntry>,
    #[cfg(feature = "transform")]
    transforms: Vec<String>,
}

impl EngineSetup {
    fn of(
        #[cfg_attr(not(feature = "transform"), allow(unused_variables))] app: Option<&App>,
        ini: Vec<PhpIniEntry>,
    ) -> Self {
        Self {
            ini,
            #[cfg(feature = "transform")]
            transforms: app.map_or_else(Vec::new, |app| {
                crate::transform::identities(&app.transforms)
            }),
        }
    }

    /// `error` from configuring PHP with this setup, which names its transforms
    /// when they are what PHP starts without, or the startup INI entry whose
    /// value PHP cannot read.
    fn unapplied(&self, error: crate::Error) -> crate::Error {
        #[cfg(feature = "transform")]
        if !self.transforms.is_empty() && already_configured(&error) {
            return crate::TransformError::PhpAlreadyStarted.into();
        }
        engine_error(&error)
            .and_then(|engine| php_ini::unreadable(&self.ini, engine))
            .map_or(error, Into::into)
    }

    fn ensure_same(&self, engine: &Self) -> crate::Result<()> {
        if let Some(directive) = php_ini::first_difference(&self.ini, &engine.ini) {
            return Err(RequestError::PhpIniConflict {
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

/// The reason PHP gave when it could not be configured or started.
fn engine_error(error: &crate::Error) -> Option<&SapiError> {
    match error {
        crate::Error::Initialization(error) => Some(error),
        #[cfg(feature = "native")]
        crate::Error::Native(crate::PhpNativeError::Engine(error)) => Some(error),
        _ => None,
    }
}

fn already_configured(error: &crate::Error) -> bool {
    matches!(
        engine_error(error),
        Some(SapiError::AlreadyConfigured | SapiError::AlreadyInitialized)
    )
}

/// Configures PHP with `config` and the Rust functions and classes of `app`.
/// Without a `config`, PHP keeps the one it has and must have the same
/// functions and classes.
fn configure_php(
    #[cfg_attr(not(feature = "native"), allow(unused_variables))] app: Option<&App>,
    config: Option<SapiConfig>,
) -> crate::Result<()> {
    #[cfg(feature = "native")]
    {
        let functions = app.map_or(&[][..], |app| &app.functions);
        let classes = app.map_or(&[][..], |app| &app.classes);
        match crate::php_function::configure(functions, classes, config) {
            Err(crate::PhpNativeError::Engine(error))
                if functions.is_empty() && classes.is_empty() =>
            {
                return Err(error.into());
            }
            configured => configured?,
        }
    }
    #[cfg(not(feature = "native"))]
    if let Some(config) = config {
        Engine::configure(config)?;
    }
    Ok(())
}

/// Whether an app's request already configured the PHP of this process.
#[cfg(all(feature = "serve", feature = "native"))]
pub(crate) fn has_configured_php() -> bool {
    let setup = ENGINE_SETUP.lock().unwrap_or_else(PoisonError::into_inner);
    setup.is_some()
}

/// Configures the PHP of a linked worker that serves `app`. When a request in
/// this process already configured PHP, the worker serves with that PHP, which
/// needs the same INI entries and transforms. PHP that the program itself
/// configured or started has other settings.
#[cfg(feature = "serve")]
pub(crate) fn configure_linked_worker(
    app: Option<&App>,
    ini: &[PhpIniEntry],
    config: SapiConfig,
) -> Result<(), ApplicationWorkerBootstrapError> {
    let setup = EngineSetup::of(app, ini.to_vec());
    let mut applied = ENGINE_SETUP.lock().unwrap_or_else(PoisonError::into_inner);
    let config = match applied.as_ref() {
        None => Some(config),
        Some(applied) => {
            setup
                .ensure_same(applied)
                .map_err(ApplicationWorkerBootstrapError::App)?;
            None
        }
    };
    configure_php(app, config).map_err(|error| {
        if already_configured(&error) {
            return ApplicationWorkerBootstrapError::PhpStartedBeforeServing;
        }
        ApplicationWorkerBootstrapError::App(setup.unapplied(error))
    })?;
    *applied = Some(setup);
    Ok(())
}

impl App {
    /// Builds an in-process HTTP `GET` request to the application's front controller.
    ///
    /// Targets `public/index.php` by default, or `[app] front_controller` from
    /// `ripht.toml` when [`App::load_config`] has been called. Finish the
    /// builder with [`AppWebRequest::send`].
    ///
    /// ```rust,no_run
    /// use ripht::App;
    ///
    /// let response = App::discover("hello")?
    ///     .get("/hello?name=Rust")
    ///     .header("Accept", "application/json")
    ///     .send()?;
    /// assert_eq!(response.status(), 200);
    /// # Ok::<(), ripht::Error>(())
    /// ```
    pub fn get(&self, uri: impl Into<String>) -> AppWebRequest<'_> {
        self.request(Method::Get, uri)
    }

    /// Builds an in-process HTTP `POST` request to the application's front controller.
    ///
    /// Attach a payload with [`AppWebRequest::body`] and
    /// [`AppWebRequest::content_type`], then execute with [`AppWebRequest::send`].
    pub fn post(&self, uri: impl Into<String>) -> AppWebRequest<'_> {
        self.request(Method::Post, uri)
    }

    /// Builds an in-process HTTP request with an explicit [`Method`] to the
    /// application's front controller.
    pub fn request(&self, method: Method, uri: impl Into<String>) -> AppWebRequest<'_> {
        AppWebRequest {
            app: self,
            request: WebRequest::new(method).uri(uri),
        }
    }

    /// Builds an in-process CLI invocation of the application's discovered
    /// console script (`artisan`, `bin/console`, `console`, or `bin/app`).
    ///
    /// Each element of `args` is passed to PHP in `$argv`. Execute the
    /// command with [`AppCommand::output`].
    ///
    /// ```rust,no_run
    /// use ripht::App;
    ///
    /// let output = App::discover("hello")?
    ///     .command(["--loud"])
    ///     .input("Rust\n")
    ///     .output()?;
    /// print!("{}", output.text());
    /// assert_eq!(output.exit_status(), 0);
    /// # Ok::<(), ripht::Error>(())
    /// ```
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
    ) -> Result<(), RequestError> {
        let Some(env_vars) = &self.env_vars else {
            return Ok(());
        };
        for entry in env_vars.entries() {
            let name = entry.key().as_os_str();
            let key = name
                .to_str()
                .ok_or_else(|| RequestError::EnvVarKey(name.to_owned()))?;
            if vars.iter().any(|(name, _)| name == key) {
                continue;
            }
            let value = entry
                .value()
                .as_os_str()
                .to_str()
                .ok_or_else(|| RequestError::EnvVarValue(key.to_owned()))?;
            vars.push((key.to_owned(), value.to_owned()));
        }

        Ok(())
    }

    /// Runs one request with the application's INI entries, transforms, Rust
    /// functions and classes, and trace selection.
    fn execute(&self, mut context: ExecutionContext) -> crate::Result<ExecutionResult> {
        #[cfg(feature = "serve")]
        if self.needs_linked_extensions() {
            return Err(RequestError::ExtensionsNeedServe.into());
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
    /// with. In a linked worker PHP also gets the settings it serves with.
    fn configure_engine(&self) -> crate::Result<()> {
        let setup = EngineSetup::of(
            Some(self),
            php_ini::entries(self.config.as_ref(), &self.php_ini),
        );
        let mut applied = ENGINE_SETUP.lock().unwrap_or_else(PoisonError::into_inner);
        let config = match applied.as_ref() {
            None => self.engine_config(&setup.ini)?,
            Some(applied) => {
                setup.ensure_same(applied)?;
                None
            }
        };
        let configure = |config| match &self.trace {
            Some(_) => self.configure_tracing(applied.is_none(), config),
            None => configure_php(Some(self), config),
        };
        // PHP this program configured itself keeps that configuration, with which
        // a linked worker cannot serve.
        let mut own_php = false;
        match configure(config) {
            Err(error) if !self.needs_config(&setup.ini) && already_configured(&error) => {
                own_php = true;
                configure(None)
            }
            configured => configured,
        }
        .map_err(|error| setup.unapplied(error))?;
        let started = if self.trace.is_some() || !setup.ini.is_empty() {
            Engine::start()
        } else {
            Ok(())
        };
        if self.trace.is_some() && started.is_ok() && !Engine::can_trace_functions() {
            return Err(TraceError::NotRegistered.into());
        }
        let checked = php_ini::check(&setup.ini, &started);
        if !own_php {
            *applied = Some(setup);
        }
        checked?;
        Ok(started?)
    }

    /// The configuration a linked worker serves with, or PHP's with `ini` and
    /// this application's transforms when it has either.
    fn engine_config(&self, ini: &[PhpIniEntry]) -> crate::Result<Option<SapiConfig>> {
        #[cfg(feature = "serve")]
        if let Some(config) = crate::serve::undispatched_worker_config(self, ini)? {
            return Ok(Some(config));
        }
        Ok(self
            .needs_config(ini)
            .then(|| self.with_transforms(php_ini::apply(SapiConfig::new(), ini))))
    }

    /// Whether this application cannot run on PHP that something else configured.
    fn needs_config(&self, ini: &[PhpIniEntry]) -> bool {
        #[cfg(feature = "transform")]
        if !self.transforms.is_empty() {
            return true;
        }
        !ini.is_empty()
    }

    /// `config` with this application's transforms.
    pub(crate) fn with_transforms(&self, config: SapiConfig) -> SapiConfig {
        #[cfg(feature = "transform")]
        let config = crate::transform::apply(config, &self.transforms);
        config
    }

    /// Configures PHP with the tracer registered, together with `config` and
    /// this application's Rust functions and classes when it has any. After the
    /// process's first app request PHP has its functions and classes already.
    fn configure_tracing(
        &self,
        #[cfg_attr(not(feature = "native"), allow(unused_variables))] first_request: bool,
        config: Option<SapiConfig>,
    ) -> crate::Result<()> {
        let required = config.is_some();
        let tracing = config.unwrap_or_default().function_tracing(true);
        #[cfg(feature = "native")]
        let tracing = if self.functions.is_empty() && self.classes.is_empty() {
            crate::php_function::configure(&[], &[], None)?;
            Some(tracing)
        } else {
            configure_php(Some(self), first_request.then_some(tracing))?;
            None
        };
        #[cfg(not(feature = "native"))]
        let tracing = Some(tracing);
        if let Some(tracing) = tracing {
            // An engine configured or started earlier keeps its configuration
            // and may still trace. The app's INI entries and transforms cannot
            // apply to it.
            match Engine::configure(tracing) {
                Err(error) if required => return Err(error.into()),
                _ => {}
            }
        }
        Ok(())
    }

    fn resolve_entrypoint(
        &self,
        relative: &Path,
        directory: bool,
    ) -> Result<PathBuf, RequestError> {
        let path = self.root().join(relative);
        let resolved = path
            .canonicalize()
            .map_err(|source| RequestError::Entrypoint {
                path: path.clone(),
                source,
            })?;
        if !resolved.starts_with(self.root()) {
            return Err(RequestError::Entrypoint {
                path,
                source: io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "path leaves the application",
                ),
            });
        }
        if directory && !resolved.is_dir() {
            return Err(RequestError::Entrypoint {
                path,
                source: io::Error::new(io::ErrorKind::NotADirectory, "expected a public directory"),
            });
        }
        if !directory && !resolved.is_file() {
            return Err(RequestError::Entrypoint {
                path,
                source: io::Error::new(io::ErrorKind::InvalidInput, "expected a PHP script"),
            });
        }
        Ok(ripht_php_sapi::php_path(&resolved).into_owned())
    }
}

/// Builder for an in-process HTTP request to an [`App`]'s front controller.
///
/// Create one with [`App::get`], [`App::post`], or [`App::request`], chain any
/// headers, cookies, body, or per-request overrides, and call
/// [`send`](Self::send) to run PHP directly inside the current process.
///
/// PHP warnings, exceptions, and fatal errors are returned inside the
/// [`ExecutionResult`] (`has_errors()`, `errors()`, `messages()`) rather than
/// terminating your Rust process. Because Ripht links non-thread-safe PHP,
/// only one request may execute per process at a time; concurrent calls from
/// another thread return [`Error::ConcurrentEntry`](crate::Error::ConcurrentEntry).
#[must_use = "`send` runs the request"]
pub struct AppWebRequest<'app> {
    app: &'app App,
    request: WebRequest,
}

impl AppWebRequest<'_> {
    /// Adds an HTTP request header (exposed to PHP as `$_SERVER['HTTP_*']`).
    pub fn header(self, name: impl Into<String>, value: impl AsRef<[u8]>) -> Self {
        self.configure(|request| request.header(name, value))
    }

    /// Adds multiple HTTP request headers in iteration order.
    pub fn headers<I, K, V>(self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: AsRef<[u8]>,
    {
        self.configure(|request| request.headers(headers))
    }

    /// Adds a cookie (exposed to PHP in `$_COOKIE`).
    pub fn cookie(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.cookie(name, value))
    }

    /// Adds multiple cookies in iteration order.
    pub fn cookies<I, K, V>(self, cookies: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.configure(|request| request.cookies(cookies))
    }

    /// Sets the raw HTTP request body (read by PHP from `php://input` or
    /// parsed into `$_POST` for form content types).
    pub fn body(self, body: impl Into<Vec<u8>>) -> Self {
        self.configure(|request| request.body(body))
    }

    /// Sets the `Content-Type` request header (for example, `"application/json"`).
    pub fn content_type(self, content_type: impl Into<String>) -> Self {
        self.configure(|request| request.content_type(content_type))
    }

    /// Sets an environment variable for this request only, overriding any
    /// matching variable attached with [`App::env_vars`].
    pub fn env(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.env(name, value))
    }

    /// Sets multiple per-request environment variables, overriding matching
    /// variables from [`App::env_vars`].
    pub fn envs<I, K, V>(self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.configure(|request| request.envs(values))
    }

    /// Sets a per-request PHP INI override (`PHP_INI_USER` / `PHP_INI_ALL`).
    ///
    /// For startup-only (`PHP_INI_SYSTEM`) directives such as `opcache.*` or
    /// `disable_functions`, use [`App::php_ini`] instead.
    pub fn ini(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.configure(|request| request.ini(name, value))
    }

    /// Sets the `SERVER_NAME` value PHP sees in `$_SERVER`.
    pub fn server_name(self, name: impl Into<String>) -> Self {
        self.configure(|request| request.server_name(name))
    }

    /// Controls whether PHP sees `$_SERVER['HTTPS'] = 'on'` for this request.
    pub fn https(self, enabled: bool) -> Self {
        self.configure(|request| request.https(enabled))
    }

    /// Customizes the underlying [`WebRequest`] directly for settings without
    /// a dedicated shorthand method on `AppWebRequest`.
    pub fn configure(self, configure: impl FnOnce(WebRequest) -> WebRequest) -> Self {
        Self {
            request: configure(self.request),
            ..self
        }
    }

    /// Executes the application's front controller in-process and buffers its
    /// status, headers, body, and PHP diagnostic messages.
    ///
    /// # Errors
    ///
    /// - [`Error::Request`](crate::Error::Request) if the public directory or
    ///   front controller cannot be resolved inside [`App::root`], an
    ///   environment variable is not valid UTF-8, a startup INI directive is
    ///   unknown, has a value PHP cannot read or conflicts with an earlier app
    ///   in the same process, or the app has extensions registered for
    ///   `App::serve`.
    /// - [`Error::ConcurrentEntry`](crate::Error::ConcurrentEntry) if another
    ///   thread is currently inside PHP.
    /// - [`Error::Trace`](crate::Error::Trace),
    ///   [`Error::Initialization`](crate::Error::Initialization), or
    ///   [`Error::Execution`](crate::Error::Execution) for tracing or SAPI
    ///   failures.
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
            .map_err(RequestError::Web)?;
        self.app.request_env_vars(&mut context.env_vars)?;
        self.app.execute(context)
    }
}

/// Builder for an in-process CLI invocation of an [`App`]'s console script.
///
/// Create one with [`App::command`], optionally attach input bytes, environment
/// variables, or per-request INI overrides, and run it with
/// [`output`](Self::output).
///
/// Bytes passed to [`input`](Self::input) populate `php://input` (not the
/// process's inherited `STDIN` descriptor). The returned [`ExecutionResult`]
/// carries the buffered stdout bytes and the PHP exit code (`exit_status()`,
/// or `255` after a fatal error).
#[must_use = "`output` runs the command"]
pub struct AppCommand<'app> {
    app: &'app App,
    request: CliRequest,
}

impl AppCommand<'_> {
    /// Sets the bytes PHP reads from `php://input` during this command.
    ///
    /// Note that this does not feed the process's `STDIN` file descriptor.
    pub fn input(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.request = self.request.input(input);
        self
    }

    /// Sets an environment variable for this command only, overriding any
    /// matching variable attached with [`App::env_vars`].
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.request = self.request.env(name, value);
        self
    }

    /// Sets multiple per-command environment variables, overriding matching
    /// variables from [`App::env_vars`].
    pub fn envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.request = self.request.envs(values);
        self
    }

    /// Sets a per-command PHP INI override (`PHP_INI_USER` / `PHP_INI_ALL`).
    pub fn ini(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.request = self.request.ini(name, value);
        self
    }

    /// Runs the discovered console script in-process and buffers its output
    /// and exit status.
    ///
    /// # Errors
    ///
    /// - [`Error::Request`](crate::Error::Request) (with
    ///   [`RequestError::MissingConsole`]) if no console script was found
    ///   in the application, or if entrypoint resolution, UTF-8 env checks,
    ///   or startup INI validation fail.
    /// - [`Error::ConcurrentEntry`](crate::Error::ConcurrentEntry) if another
    ///   thread is currently inside PHP.
    /// - [`Error::Trace`](crate::Error::Trace),
    ///   [`Error::Initialization`](crate::Error::Initialization), or
    ///   [`Error::Execution`](crate::Error::Execution) for tracing or SAPI
    ///   failures.
    pub fn output(self) -> crate::Result<ExecutionResult> {
        let console = self
            .app
            .console()
            .ok_or_else(|| RequestError::MissingConsole(self.app.root().to_owned()))?;
        let script = self
            .app
            .resolve_entrypoint(console.script().declared(), false)?;
        let mut context = self.request.build(script).map_err(RequestError::Cli)?;
        self.app.request_env_vars(&mut context.env_vars)?;
        self.app.execute(context)
    }
}

/// Reason an in-process [`App`] request or console command could not be prepared.
#[derive(Debug)]
#[non_exhaustive]
pub enum RequestError {
    /// The front controller, console script, or public directory could not be
    /// resolved inside [`App::root`].
    Entrypoint {
        /// The path Ripht tried to resolve.
        path: PathBuf,
        /// The underlying filesystem or containment error.
        source: io::Error,
    },
    /// No console script (`artisan`, `bin/console`, `console`, or `bin/app`)
    /// was found in the application directory.
    MissingConsole(PathBuf),
    /// An environment variable name is not valid UTF-8 and cannot be passed to PHP.
    EnvVarKey(OsString),
    /// The value of the named environment variable is not valid UTF-8.
    EnvVarValue(String),
    /// Building the underlying [`WebRequest`] failed.
    Web(crate::execution::WebRequestError),
    /// Building the underlying [`CliRequest`] failed.
    Cli(crate::execution::CliRequestError),
    /// The application has extensions (`App::extensions`) or PHP children
    /// (`App::children`), which run only in the workers of `App::serve` and
    /// `App::pool`.
    #[cfg(feature = "serve")]
    ExtensionsNeedServe,
    /// PHP does not recognize a startup INI directive from `[php.ini]` or
    /// [`App::php_ini`].
    UnknownIniDirective {
        /// The unrecognized PHP INI directive name.
        directive: String,
        /// Where the directive came from (for example, `ripht.toml line 4` or `App::php_ini`).
        origin: String,
    },
    /// PHP cannot read the value of a startup INI directive from `[php.ini]` or
    /// [`App::php_ini`] as `php.ini` text.
    UnreadableIniDirective {
        /// The PHP INI directive name.
        directive: String,
        /// Where the directive came from (for example, `ripht.toml line 4` or `App::php_ini`).
        origin: String,
    },
    /// The process's PHP engine was already started for an earlier app with
    /// different startup INI directives (`[php.ini]` / [`App::php_ini`]).
    ///
    /// Because one process hosts one PHP engine, apps with different startup
    /// INI settings must run in separate processes.
    PhpIniConflict {
        /// The first directive whose startup value differs.
        directive: String,
    },
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entrypoint { path, source } => {
                write!(f, "{}: {source}", ripht_php_sapi::php_path(path).display())
            }
            Self::MissingConsole(root) => write!(
                f,
                "no PHP console script found in {}",
                ripht_php_sapi::php_path(root).display()
            ),
            Self::EnvVarKey(key) => {
                write!(f, "PHP requires a UTF-8 environment name: {key:?}")
            }
            Self::EnvVarValue(key) => write!(f, "PHP requires a UTF-8 value for {key}"),
            Self::Web(error) => error.fmt(f),
            Self::Cli(error) => error.fmt(f),
            #[cfg(feature = "serve")]
            Self::ExtensionsNeedServe => f.write_str(
                "extensions and PHP children run only in served workers: use App::serve or App::pool",
            ),
            Self::UnknownIniDirective { directive, origin } => {
                write!(f, "PHP does not know the INI directive {directive:?} from {origin}")
            }
            Self::UnreadableIniDirective { directive, origin } => write!(
                f,
                "PHP cannot read the value of the INI directive {directive:?} from {origin}: put a value with characters such as ~, ( or & in quotes, as in php.ini",
            ),
            Self::PhpIniConflict { directive } => write!(
                f,
                "PHP in this process was configured with other INI entries than this app's [php.ini] and App::php_ini, starting at {directive:?}; run apps with different entries in separate processes",
            ),
        }
    }
}

impl Error for RequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Entrypoint { source, .. } => source.source(),
            Self::Web(error) => error.source(),
            Self::Cli(error) => error.source(),
            Self::MissingConsole(_)
            | Self::EnvVarKey(_)
            | Self::EnvVarValue(_)
            | Self::UnknownIniDirective { .. }
            | Self::UnreadableIniDirective { .. }
            | Self::PhpIniConflict { .. } => None,
            #[cfg(feature = "serve")]
            Self::ExtensionsNeedServe => None,
        }
    }
}
