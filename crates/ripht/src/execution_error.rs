use std::error::Error;
use std::fmt;

use ripht_php_sapi::{ExecutionError as SapiExecutionError, SapiError};

use crate::command::CommandExecutionError;

/// Errors from PHP execution through the Ripht facade.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExecutionError {
    /// Another caller currently occupies the non-ZTS PHP engine.
    ConcurrentEntry,
    /// A request's startup failed earlier in this process, so the engine runs
    /// no further request; replace the process.
    Retired,
    /// An engine call was made from inside an engine call on the same thread,
    /// such as a hook or a native.
    Reentrant,
    /// PHP execution failed before an ordinary exit status was produced.
    Execution(SapiExecutionError),
    /// PHP engine configuration or initialization failed.
    Initialization(SapiError),
    /// PHP command preparation, execution, or output failed.
    Command(CommandExecutionError),
}

impl ExecutionError {
    /// Return a stable reason code for the failure category.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ConcurrentEntry => "execution.concurrent_entry",
            Self::Retired => "execution.retired",
            Self::Reentrant => "execution.reentrant_call",
            Self::Execution(_) => "execution.failed",
            Self::Initialization(_) => "execution.initialization_failed",
            Self::Command(_) => "execution.command_failed",
        }
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConcurrentEntry => {
                write!(formatter, "another caller is inside the PHP engine")
            }
            Self::Retired => write!(
                formatter,
                "the PHP engine is retired: a request's startup failed in this process"
            ),
            Self::Reentrant => write!(
                formatter,
                "a PHP engine call was made from inside an engine call on this thread"
            ),
            Self::Execution(error) => write!(formatter, "{error}"),
            Self::Initialization(error) => write!(formatter, "{error}"),
            Self::Command(error) => write!(formatter, "{error}"),
        }
    }
}

impl Error for ExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConcurrentEntry | Self::Retired | Self::Reentrant => None,
            Self::Execution(error) => Some(error),
            Self::Initialization(error) => Some(error),
            Self::Command(error) => Some(error),
        }
    }
}

impl From<SapiExecutionError> for ExecutionError {
    fn from(error: SapiExecutionError) -> Self {
        match error {
            SapiExecutionError::WrongThread => Self::ConcurrentEntry,
            SapiExecutionError::EngineRetired
            | SapiExecutionError::Initialization(SapiError::EngineRetired) => Self::Retired,
            SapiExecutionError::ReentrantCall
            | SapiExecutionError::Initialization(SapiError::ReentrantCall) => Self::Reentrant,
            SapiExecutionError::Initialization(error) => Self::Initialization(error),
            error => Self::Execution(error),
        }
    }
}

impl From<SapiError> for ExecutionError {
    fn from(error: SapiError) -> Self {
        match error {
            SapiError::WrongThread => Self::ConcurrentEntry,
            SapiError::EngineRetired => Self::Retired,
            SapiError::ReentrantCall => Self::Reentrant,
            error => Self::Initialization(error),
        }
    }
}

impl From<CommandExecutionError> for ExecutionError {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reentrant_call_has_its_own_code() {
        for error in [
            ExecutionError::from(SapiError::ReentrantCall),
            ExecutionError::from(SapiExecutionError::ReentrantCall),
            ExecutionError::from(CommandExecutionError::Execution(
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
            ExecutionError::from(SapiError::EngineRetired),
            ExecutionError::from(SapiExecutionError::EngineRetired),
            ExecutionError::from(SapiExecutionError::Initialization(SapiError::EngineRetired)),
            ExecutionError::from(CommandExecutionError::Execution(
                SapiExecutionError::EngineRetired,
            )),
        ] {
            assert_eq!(error.code(), "execution.retired", "{error:?}");
            assert!(error.to_string().contains("retired"), "{error}");
        }
    }
}
