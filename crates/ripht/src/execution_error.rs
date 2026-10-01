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
            Self::Execution(error) => write!(formatter, "{error}"),
            Self::Initialization(error) => write!(formatter, "{error}"),
            Self::Command(error) => write!(formatter, "{error}"),
        }
    }
}

impl Error for ExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConcurrentEntry => None,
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
            SapiExecutionError::Initialization(error) => Self::Initialization(error),
            error => Self::Execution(error),
        }
    }
}

impl From<SapiError> for ExecutionError {
    fn from(error: SapiError) -> Self {
        match error {
            SapiError::WrongThread => Self::ConcurrentEntry,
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
            CommandExecutionError::Execution(SapiExecutionError::Initialization(error)) => {
                Self::Initialization(error)
            }
            error => Self::Command(error),
        }
    }
}
