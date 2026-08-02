//! Request builders that turn HTTP or CLI shapes into an
//! [`ExecutionContext`].
//!
//! [`WebRequest`] simulates an HTTP request (method, URI, headers, body →
//! `$_SERVER`, `$_GET`, `php://input`, ...). [`CliRequest`] mimics
//! `php script.php args...` with byte-exact `$argv`. With the `http`
//! feature, [`from_http_parts`]/[`from_http_request`] map real `http`-crate
//! requests directly.

pub mod cli;
pub mod web;

use std::path::Path;

pub use cli::{CliRequest, CliRequestError};
pub use web::{InvalidMethod, Method, WebRequest, WebRequestError};

#[cfg(feature = "http")]
pub use web::{from_http_parts, from_http_request};

use crate::ExecutionContext;

/// Common error type for all SAPI adapters.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AdapterError {
    /// Script file was not found.
    ScriptNotFound(std::path::PathBuf),
    /// Required configuration is missing.
    MissingConfiguration(String),
    /// Invalid configuration value.
    InvalidConfiguration {
        /// Which field was invalid.
        field: String,
        /// The rejected value.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
    /// Web-specific errors.
    Web(WebRequestError),
    /// CLI-specific errors.
    Cli(CliRequestError),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScriptNotFound(path) => {
                write!(f, "Script not found: {}", path.display())
            }
            Self::MissingConfiguration(field) => {
                write!(f, "Missing required configuration: {}", field)
            }
            Self::InvalidConfiguration {
                field,
                value,
                reason,
            } => {
                write!(
                    f,
                    "Invalid configuration for '{}' = '{}': {}",
                    field, value, reason
                )
            }
            Self::Web(err) => write!(f, "Web adapter error: {}", err),
            Self::Cli(err) => write!(f, "CLI adapter error: {}", err),
        }
    }
}

impl std::error::Error for AdapterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Web(err) => Some(err),
            Self::Cli(err) => Some(err),
            _ => None,
        }
    }
}

impl From<WebRequestError> for AdapterError {
    fn from(err: WebRequestError) -> Self {
        Self::Web(err)
    }
}

impl From<CliRequestError> for AdapterError {
    fn from(err: CliRequestError) -> Self {
        Self::Cli(err)
    }
}

/// A request shape that builds into an [`ExecutionContext`].
///
/// [`WebRequest`] and [`CliRequest`] implement it, so generic host code can
/// accept either through one bound. Custom adapters implement `build` and
/// map their errors into [`AdapterError`].
///
/// # Examples
///
/// ```no_run
/// use ripht_php_sapi::{AdapterError, ExecutionContext, PhpSapiAdapter, WebRequest};
///
/// fn prepare(adapter: impl PhpSapiAdapter) -> Result<ExecutionContext, AdapterError> {
///     adapter.build("/var/www/index.php")
/// }
///
/// let ctx = prepare(WebRequest::get().with_uri("/health"))?;
/// # Ok::<(), AdapterError>(())
/// ```
pub trait PhpSapiAdapter {
    /// Build an execution context from the configured adapter.
    ///
    /// This method consumes the adapter and produces an `ExecutionContext` ready
    /// for execution. The script path is validated for existence, and all adapter
    /// configuration is converted into the appropriate server variables, environment
    /// variables, and execution parameters.
    ///
    /// # Arguments
    ///
    /// * `script_path` - Path to the PHP script to execute. Must exist and be readable.
    ///
    /// # Returns
    ///
    /// - `Ok(ExecutionContext)` - Ready to execute
    /// - `Err(AdapterError)` - Configuration or validation error
    ///
    /// # Errors
    ///
    /// This method will return an error if:
    /// - The script file does not exist
    /// - Required configuration is missing
    /// - Configuration values are invalid
    /// - Adapter-specific validation fails
    fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, AdapterError>;

    /// Validate that a script path exists and is accessible.
    ///
    /// This is a utility method that adapters can use for consistent path validation.
    /// It converts the path to an absolute path when possible and checks for existence.
    ///
    /// # Arguments
    ///
    /// * `script_path` - Path to validate
    ///
    /// # Returns
    ///
    /// - `Ok(PathBuf)` - Validated, absolute path
    /// - `Err(AdapterError::ScriptNotFound)` - Path does not exist
    fn validate_script_path(
        script_path: impl AsRef<Path>,
    ) -> Result<std::path::PathBuf, AdapterError>
    where
        Self: Sized,
    {
        let path = script_path
            .as_ref()
            .to_path_buf();

        if !path.exists() {
            return Err(AdapterError::ScriptNotFound(path));
        }

        // Try to canonicalize, but fall back to original path if it fails
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
    }

    /// Validate a configuration field is not empty.
    ///
    /// Utility method for validating string configuration fields.
    ///
    /// # Arguments
    ///
    /// * `field_name` - Name of the field for error reporting
    /// * `value` - Value to validate
    ///
    /// # Returns
    ///
    /// - `Ok(())` - Value is non-empty
    /// - `Err(AdapterError::MissingConfiguration)` - Value is empty
    fn validate_non_empty(
        field_name: &str,
        value: &str,
    ) -> Result<(), AdapterError>
    where
        Self: Sized,
    {
        if value.is_empty() {
            Err(AdapterError::MissingConfiguration(field_name.to_string()))
        } else {
            Ok(())
        }
    }

    /// Validate a configuration field against a predicate.
    ///
    /// Utility method for custom field validation.
    ///
    /// # Arguments
    ///
    /// * `field_name` - Name of the field for error reporting
    /// * `value` - Value to validate
    /// * `predicate` - Validation function
    /// * `error_reason` - Reason for validation failure
    ///
    /// # Returns
    ///
    /// - `Ok(())` - Validation passed
    /// - `Err(AdapterError::InvalidConfiguration)` - Validation failed
    fn validate_field<T, F>(
        field_name: &str,
        value: &T,
        predicate: F,
        error_reason: &str,
    ) -> Result<(), AdapterError>
    where
        Self: Sized,
        T: std::fmt::Display,
        F: FnOnce(&T) -> bool,
    {
        if predicate(value) {
            Ok(())
        } else {
            Err(AdapterError::InvalidConfiguration {
                field: field_name.to_string(),
                value: value.to_string(),
                reason: error_reason.to_string(),
            })
        }
    }
}

// Implementations for existing adapters
impl PhpSapiAdapter for WebRequest {
    fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, AdapterError> {
        self.build(script_path)
            .map_err(AdapterError::from)
    }
}

impl PhpSapiAdapter for CliRequest {
    fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, AdapterError> {
        self.build(script_path)
            .map_err(AdapterError::from)
    }
}

// AdapterError and PhpSapiAdapter are already defined in this module and public

#[cfg(test)]
mod tests;
