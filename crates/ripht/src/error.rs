#[cfg(feature = "run")]
use ripht_php_sapi::{ExecutionError as SapiExecutionError, SapiError, TraceError};

#[cfg(feature = "run")]
use crate::command::CommandExecutionError;

/// Unified error type returned by top-level [`ripht`](crate) operations.
///
/// Wraps failures from Composer discovery, `ripht.toml` configuration,
/// environment-variable loading, in-process PHP execution, native function/class
/// registration, source indexing, and HTTP serving. Call [`Error::code`] for a
/// stable identifier suitable for logs or structured error payloads.
///
/// The text holds the whole reason in one line. [`source`](std::error::Error::source)
/// is the source of the wrapped error, which each variant gives directly.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Composer project discovery failed (missing or unreadable `composer.json`).
    #[cfg(feature = "app")]
    #[error(transparent)]
    Discovery(#[from] ripht_app::DiscoveryError),
    /// Loading `ripht.toml` or `RIPHT_*` configuration overrides failed.
    #[cfg(feature = "app")]
    #[error(transparent)]
    Config(#[from] ripht_app::ConfigError),
    /// Building an `ApplicationPlan` failed (for example, `App::php_ini` used
    /// without `App::load_config`).
    #[cfg(feature = "app")]
    #[error(transparent)]
    Plan(#[from] ripht_app::PlanError),
    /// Preparing an in-process `App` web request or console command failed.
    #[cfg(all(feature = "app", feature = "run"))]
    #[error(transparent)]
    Request(#[from] crate::app::RequestError),
    /// The application inside this executable could not be unpacked, or its
    /// unpacked files are damaged.
    #[cfg(all(feature = "embed", any(target_os = "linux", target_os = "macos")))]
    #[error(transparent)]
    Embedded(#[from] crate::app::EmbeddedAppError),
    /// A linked PHP worker process could not start or complete its worker loop.
    #[cfg(feature = "serve")]
    #[error(transparent)]
    Worker(#[from] crate::ApplicationWorkerError),
    /// Starting, running, or shutting down an HTTP server failed.
    #[cfg(feature = "serve")]
    #[error(transparent)]
    Serve(#[from] crate::ServeError),
    /// Building an `EnvVars` bundle (or reading a `.env` file) failed.
    #[cfg(feature = "env")]
    #[error(transparent)]
    EnvVars(#[from] ripht_app::EnvVarsBuildError),
    /// An environment variable value could not be decoded as UTF-8.
    #[cfg(feature = "env")]
    #[error(transparent)]
    EnvVarValue(#[from] ripht_app::VarError),
    /// Building or registering a `PhpFunction`, `PhpClass`, or `PhpNamespace` failed.
    #[cfg(all(feature = "app", feature = "native"))]
    #[error(transparent)]
    Native(#[from] crate::PhpNativeError),
    /// The application's transforms cannot apply to PHP in this process.
    #[cfg(feature = "transform")]
    #[error(transparent)]
    Transform(#[from] crate::TransformError),
    /// Parsing or indexing PHP source files failed.
    #[cfg(feature = "ast")]
    #[error(transparent)]
    Source(#[from] ripht_php_ast::SourceError),
    /// Another thread is already executing PHP in this process.
    ///
    /// Ripht links non-thread-safe PHP, so one process runs one PHP request at
    /// a time. Run in-process Rust tests with `-- --test-threads=1`, or serve
    /// concurrent traffic across worker processes with `App::serve`.
    #[cfg(feature = "run")]
    #[error("another caller is inside the PHP engine")]
    ConcurrentEntry,
    /// The process's PHP engine was retired after an earlier request failed
    /// during startup and cannot run further requests; start a fresh process.
    #[cfg(feature = "run")]
    #[error("the PHP engine is retired: a request's startup failed in this process")]
    Retired,
    /// A PHP engine API was called recursively from inside an active PHP
    /// execution on the same thread (for example, inside a hook or native callback).
    #[cfg(feature = "run")]
    #[error("a PHP engine call was made from inside an engine call on this thread")]
    Reentrant,
    /// Running PHP failed before a normal HTTP status or CLI exit code was produced.
    #[cfg(feature = "run")]
    #[error(transparent)]
    Execution(SapiExecutionError),
    /// Configuring or starting the embedded PHP SAPI engine failed.
    #[cfg(feature = "run")]
    #[error(transparent)]
    Initialization(SapiError),
    /// Preparing, running, or writing output for a parsed `Command` failed.
    #[cfg(feature = "run")]
    #[error(transparent)]
    Command(CommandExecutionError),
    /// A function-trace pattern was invalid, or PHP was already started without
    /// tracing enabled.
    #[cfg(feature = "run")]
    #[error(transparent)]
    Trace(TraceError),
}

impl Error {
    /// Returns a stable machine-readable reason code for this error
    /// category (for example, `"discovery_failed"`, `"request_invalid"`, or
    /// `"execution_concurrent_entry"`).
    pub const fn code(&self) -> &'static str {
        match self {
            #[cfg(feature = "app")]
            Self::Discovery(_) => "discovery_failed",
            #[cfg(feature = "app")]
            Self::Config(_) => "config_failed",
            #[cfg(feature = "app")]
            Self::Plan(_) => "app_invalid_plan",
            #[cfg(all(feature = "app", feature = "run"))]
            Self::Request(_) => "request_invalid",
            #[cfg(all(feature = "embed", any(target_os = "linux", target_os = "macos")))]
            Self::Embedded(_) => "embedded_app_failed",
            #[cfg(feature = "serve")]
            Self::Worker(_) => "worker_failed",
            #[cfg(feature = "serve")]
            Self::Serve(_) => "serve_failed",
            #[cfg(feature = "env")]
            Self::EnvVars(_) => "env_vars_invalid",
            #[cfg(feature = "env")]
            Self::EnvVarValue(_) => "env_vars_invalid_value",
            #[cfg(not(any(
                feature = "app",
                feature = "env",
                feature = "run",
                feature = "serve",
                feature = "ast"
            )))]
            _ => match *self {},
            #[cfg(all(feature = "app", feature = "native"))]
            Self::Native(_) => "native_registration_failed",
            #[cfg(feature = "transform")]
            Self::Transform(_) => "transform_failed",
            #[cfg(feature = "ast")]
            Self::Source(_) => "source_index_failed",
            #[cfg(feature = "run")]
            Self::ConcurrentEntry => "execution_concurrent_entry",
            #[cfg(feature = "run")]
            Self::Retired => "execution_retired",
            #[cfg(feature = "run")]
            Self::Reentrant => "execution_reentrant_call",
            #[cfg(feature = "run")]
            Self::Execution(_) => "execution_failed",
            #[cfg(feature = "run")]
            Self::Initialization(_) => "execution_initialization_failed",
            #[cfg(feature = "run")]
            Self::Command(_) => "execution_command_failed",
            #[cfg(feature = "run")]
            Self::Trace(_) => "trace_failed",
        }
    }
}

#[cfg(feature = "run")]
impl From<SapiExecutionError> for Error {
    fn from(error: SapiExecutionError) -> Self {
        match error {
            SapiExecutionError::WrongThread => Self::ConcurrentEntry,
            SapiExecutionError::EngineRetired
            | SapiExecutionError::Initialization(SapiError::EngineRetired) => Self::Retired,
            SapiExecutionError::ReentrantCall
            | SapiExecutionError::Initialization(SapiError::ReentrantCall) => Self::Reentrant,
            SapiExecutionError::Initialization(error) => Self::Initialization(error),
            SapiExecutionError::Trace(error) => error.into(),
            error => Self::Execution(error),
        }
    }
}

#[cfg(feature = "run")]
impl From<SapiError> for Error {
    fn from(error: SapiError) -> Self {
        match error {
            SapiError::WrongThread => Self::ConcurrentEntry,
            SapiError::EngineRetired => Self::Retired,
            SapiError::ReentrantCall => Self::Reentrant,
            error => Self::Initialization(error),
        }
    }
}

#[cfg(feature = "run")]
impl From<TraceError> for Error {
    fn from(error: TraceError) -> Self {
        match error {
            TraceError::Engine(error) => error.into(),
            error => Self::Trace(error),
        }
    }
}

#[cfg(feature = "run")]
impl From<CommandExecutionError> for Error {
    fn from(error: CommandExecutionError) -> Self {
        match error {
            CommandExecutionError::Execution(error) => match error.into() {
                Self::Execution(error) => Self::Command(CommandExecutionError::Execution(error)),
                engine => engine,
            },
            error => Self::Command(error),
        }
    }
}

#[cfg(all(test, feature = "run"))]
mod tests {
    use super::*;

    #[test]
    fn a_trace_error_keeps_engine_codes() {
        let refused = Error::from(SapiExecutionError::Trace(TraceError::InvalidPattern(
            "A".to_owned(),
        )));
        assert_eq!(refused.code(), "trace_failed");
        let busy = Error::from(SapiExecutionError::Trace(TraceError::Engine(
            SapiError::WrongThread,
        )));
        assert_eq!(busy.code(), "execution_concurrent_entry");
    }

    #[test]
    fn a_reentrant_call_has_its_own_code() {
        for error in [
            Error::from(SapiError::ReentrantCall),
            Error::from(SapiExecutionError::ReentrantCall),
            Error::from(CommandExecutionError::Execution(
                SapiExecutionError::ReentrantCall,
            )),
        ] {
            assert_eq!(error.code(), "execution_reentrant_call", "{error:?}");
            assert!(
                error.to_string().contains("inside an engine call"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_retired_engine_has_its_own_code() {
        for error in [
            Error::from(SapiError::EngineRetired),
            Error::from(SapiExecutionError::EngineRetired),
            Error::from(SapiExecutionError::Initialization(SapiError::EngineRetired)),
            Error::from(CommandExecutionError::Execution(
                SapiExecutionError::EngineRetired,
            )),
        ] {
            assert_eq!(error.code(), "execution_retired", "{error:?}");
            assert!(error.to_string().contains("retired"), "{error}");
        }
    }

    #[test]
    fn a_command_reports_an_engine_failure_as_a_request_does() {
        let failures: [fn() -> SapiExecutionError; 5] = [
            || SapiExecutionError::Initialization(SapiError::EngineRetired),
            || SapiExecutionError::Initialization(SapiError::ReentrantCall),
            || SapiExecutionError::Initialization(SapiError::NotInitialized),
            || SapiExecutionError::Trace(TraceError::Engine(SapiError::WrongThread)),
            || SapiExecutionError::Trace(TraceError::InvalidPattern("A".to_owned())),
        ];
        for failure in failures {
            let request = Error::from(failure());
            let command = Error::from(CommandExecutionError::Execution(failure()));

            assert_eq!(command.code(), request.code(), "{command:?}");
        }
        let startup = CommandExecutionError::Execution(SapiExecutionError::StartupFailed);
        assert_eq!(Error::from(startup).code(), "execution_command_failed");
    }

    #[test]
    fn a_cause_in_the_text_is_not_a_source() {
        let full = || std::io::Error::other("the disk is full");
        let mut errors = vec![
            Error::from(SapiError::NotInitialized),
            Error::from(SapiExecutionError::StartupFailed),
            Error::from(TraceError::InvalidPattern("A".to_owned())),
            Error::from(CommandExecutionError::Output(full())),
            Error::from(CommandExecutionError::Execution(
                SapiExecutionError::StartupFailed,
            )),
        ];
        #[cfg(feature = "app")]
        errors.push(Error::from(crate::app::RequestError::Entrypoint {
            path: "public/index.php".into(),
            source: full(),
        }));
        #[cfg(all(feature = "app", feature = "native"))]
        errors.push(Error::from(crate::PhpNativeError::from(
            SapiError::NotInitialized,
        )));
        #[cfg(all(feature = "embed", any(target_os = "linux", target_os = "macos")))]
        errors.push(Error::from(crate::app::EmbeddedAppError::Damaged {
            path: "ripht/apps".into(),
            reason: "composer.json is missing".into(),
        }));

        for error in errors {
            let source = std::error::Error::source(&error);
            assert!(source.is_none(), "{error} | {}", source.unwrap());
        }
    }
}
