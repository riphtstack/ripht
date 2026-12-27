#[cfg(feature = "run")]
use ripht_php_sapi::{ExecutionError as SapiExecutionError, SapiError, TraceError};

#[cfg(feature = "run")]
use crate::command::CommandExecutionError;

/// A discovery, configuration, execution, or serving failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Composer project discovery failed.
    #[cfg(feature = "app")]
    #[error("{0}")]
    Discovery(#[from] ripht_app::DiscoveryError),
    /// Application configuration could not be loaded.
    #[cfg(feature = "app")]
    #[error("{0}")]
    Config(#[from] ripht_app::ConfigError),
    /// An application plan could not be built.
    #[cfg(feature = "app")]
    #[error("{0}")]
    Plan(#[from] ripht_app::PlanError),
    /// An application request could not be prepared.
    #[cfg(all(feature = "app", feature = "run"))]
    #[error("{0}")]
    Request(#[from] crate::app::AppRequestError),
    /// The application inside this executable could not be unpacked or verified.
    #[cfg(all(feature = "app", feature = "run", feature = "runtime-bundle"))]
    #[error("{0}")]
    Embedded(#[from] crate::app::EmbeddedAppError),
    /// An embedded PHP worker could not start or execute its requests.
    #[cfg(feature = "serve")]
    #[error("{0}")]
    Worker(#[from] crate::ApplicationWorkerError),
    /// The PHP server could not start or finish shutdown.
    #[cfg(feature = "serve")]
    #[error("{0}")]
    Serve(#[from] crate::ServeError),
    /// Building the application's environment variables failed.
    #[cfg(feature = "env")]
    #[error("{0}")]
    EnvVars(#[from] ripht_app::EnvVarsBuildError),
    /// An application environment variable could not be read as UTF-8.
    #[cfg(feature = "env")]
    #[error("{0}")]
    EnvVarValue(#[from] ripht_app::VarError),
    /// An application native function could not be registered.
    #[cfg(all(feature = "app", feature = "native-functions"))]
    #[error("{0}")]
    Native(#[from] crate::PhpFunctionError),
    /// PHP source could not be indexed.
    #[cfg(feature = "ast")]
    #[error("{0}")]
    Source(#[from] ripht_php_ast::SourceError),
    /// Another caller currently occupies the non-ZTS PHP engine.
    #[cfg(feature = "run")]
    #[error("another caller is inside the PHP engine")]
    ConcurrentEntry,
    /// A request's startup failed earlier in this process, so the engine runs
    /// no further request; replace the process.
    #[cfg(feature = "run")]
    #[error("the PHP engine is retired: a request's startup failed in this process")]
    Retired,
    /// An engine call was made from inside an engine call on the same thread,
    /// such as a hook or a native.
    #[cfg(feature = "run")]
    #[error("a PHP engine call was made from inside an engine call on this thread")]
    Reentrant,
    /// PHP execution failed before an ordinary exit status was produced.
    #[cfg(feature = "run")]
    #[error("{0}")]
    Execution(#[source] SapiExecutionError),
    /// PHP engine configuration or initialization failed.
    #[cfg(feature = "run")]
    #[error("{0}")]
    Initialization(#[source] SapiError),
    /// PHP command preparation, execution, or output failed.
    #[cfg(feature = "run")]
    #[error("{0}")]
    Command(#[source] CommandExecutionError),
    /// A trace selection was refused, or PHP started without function tracing.
    #[cfg(feature = "run")]
    #[error("{0}")]
    Trace(#[source] TraceError),
}

impl Error {
    /// Return a stable reason code for the failure category.
    pub const fn code(&self) -> &'static str {
        match self {
            #[cfg(feature = "app")]
            Self::Discovery(_) => "discovery.failed",
            #[cfg(feature = "app")]
            Self::Config(_) => "config.failed",
            #[cfg(feature = "app")]
            Self::Plan(_) => "app.invalid_plan",
            #[cfg(all(feature = "app", feature = "run"))]
            Self::Request(_) => "request.invalid",
            #[cfg(all(feature = "app", feature = "run", feature = "runtime-bundle"))]
            Self::Embedded(_) => "embedded_app.failed",
            #[cfg(feature = "serve")]
            Self::Worker(_) => "worker.failed",
            #[cfg(feature = "serve")]
            Self::Serve(_) => "serve.failed",
            #[cfg(feature = "env")]
            Self::EnvVars(_) => "env_vars.invalid",
            #[cfg(feature = "env")]
            Self::EnvVarValue(_) => "env_vars.invalid_value",
            #[cfg(not(any(
                feature = "app",
                feature = "env",
                feature = "run",
                feature = "serve",
                feature = "ast"
            )))]
            _ => match *self {},
            #[cfg(all(feature = "app", feature = "native-functions"))]
            Self::Native(_) => "native.registration_failed",
            #[cfg(feature = "ast")]
            Self::Source(_) => "source.index_failed",
            #[cfg(feature = "run")]
            Self::ConcurrentEntry => "execution.concurrent_entry",
            #[cfg(feature = "run")]
            Self::Retired => "execution.retired",
            #[cfg(feature = "run")]
            Self::Reentrant => "execution.reentrant_call",
            #[cfg(feature = "run")]
            Self::Execution(_) => "execution.failed",
            #[cfg(feature = "run")]
            Self::Initialization(_) => "execution.initialization_failed",
            #[cfg(feature = "run")]
            Self::Command(_) => "execution.command_failed",
            #[cfg(feature = "run")]
            Self::Trace(_) => "trace.failed",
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
            CommandExecutionError::Execution(SapiExecutionError::WrongThread) => {
                Self::ConcurrentEntry
            }
            CommandExecutionError::Execution(SapiExecutionError::EngineRetired) => Self::Retired,
            CommandExecutionError::Execution(SapiExecutionError::ReentrantCall) => Self::Reentrant,
            CommandExecutionError::Execution(SapiExecutionError::Initialization(error)) => {
                Self::Initialization(error)
            }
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
        assert_eq!(refused.code(), "trace.failed");
        let busy = Error::from(SapiExecutionError::Trace(TraceError::Engine(
            SapiError::WrongThread,
        )));
        assert_eq!(busy.code(), "execution.concurrent_entry");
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
            assert_eq!(error.code(), "execution.reentrant_call", "{error:?}");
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
            assert_eq!(error.code(), "execution.retired", "{error:?}");
            assert!(error.to_string().contains("retired"), "{error}");
        }
    }
}
