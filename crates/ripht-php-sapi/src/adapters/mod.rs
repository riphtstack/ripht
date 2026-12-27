//! [`WebRequest`] builds an HTTP request (method, URI, headers, cookies, and
//! body mapped into `$_SERVER`, `$_GET`, `$_COOKIE`, `$_POST`, and
//! `php://input`). [`CliRequest`] builds a command-line invocation matching
//! `php script.php args...` with byte-exact `$argv`. With the `http` feature
//! enabled, [`from_http_parts`] and [`from_http_request`] convert `http`-crate
//! requests directly into an [`ExecutionContext`].

/// Command-line request and PHP CLI command builders (`$argv`, `php://input`, `-r`, `-l`, `-i`).
pub mod cli;
/// HTTP request builders (`$_SERVER`, `$_GET`, `$_POST`, `$_COOKIE`, `php://input`) and `http`-crate helpers.
pub mod web;

use std::path::Path;

pub use cli::{CliCommand, CliLineAction, CliRequest, CliRequestError};
pub use web::{InvalidMethod, Method, WebRequest, WebRequestError};

#[cfg(feature = "http")]
pub use web::{from_http_parts, from_http_request};

use crate::ExecutionContext;

/// Error returned when a request adapter cannot build an [`ExecutionContext`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AdapterError {
    /// No PHP script exists at the given path.
    ScriptNotFound(std::path::PathBuf),
    /// A required request setting was omitted or left empty.
    MissingConfiguration(String),
    /// A request setting failed validation.
    InvalidConfiguration {
        /// Name of the invalid setting.
        field: String,
        /// The rejected value formatted as text.
        value: String,
        /// Why the value was rejected.
        reason: String,
    },
    /// An error produced by [`WebRequest`].
    Web(WebRequestError),
    /// An error produced by [`CliRequest`].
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

/// Converts a request builder into an [`ExecutionContext`] for a PHP script.
///
/// Both [`WebRequest`] and [`CliRequest`] implement this trait so generic code
/// can accept either request style through a single bound. Custom adapters
/// implement [`build`](Self::build) and map their errors into [`AdapterError`].
///
/// # Examples
///
/// ```rust
/// use ripht_php_sapi::{AdapterError, ExecutionContext, PhpSapiAdapter, WebRequest};
///
/// # let temp = tempfile::tempdir().expect("tempdir");
/// # let script = temp.path().join("index.php");
/// # std::fs::write(&script, "<?php echo 'ok';").expect("write script");
/// fn prepare(
///     adapter: impl PhpSapiAdapter,
///     script: &std::path::Path,
/// ) -> Result<ExecutionContext, AdapterError> {
///     adapter.build(script)
/// }
///
/// let ctx = prepare(WebRequest::get().uri("/health"), &script)?;
/// # let _ = ctx;
/// # Ok::<(), AdapterError>(())
/// ```
pub trait PhpSapiAdapter {
    /// Validates the adapter settings and script path, then produces an
    /// [`ExecutionContext`] ready for [`Engine::execute`](crate::Engine::execute).
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::ScriptNotFound`] if `script_path` does not exist,
    /// or another [`AdapterError`] variant if required request settings are
    /// missing or invalid.
    fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, AdapterError>;

    /// Checks that `script_path` exists on disk and canonicalizes it when
    /// possible, stripping Windows verbatim (`\\?\`) prefixes so PHP sees a
    /// normal path in `__FILE__`.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::ScriptNotFound`] when `script_path` does not exist.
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

        // Try to canonicalize, but fall back to original path if it fails.
        // `dunce` strips the `\\?\` verbatim prefix Windows canonicalization
        // adds, which PHP would otherwise see in `__FILE__`.
        Ok(dunce::canonicalize(&path).unwrap_or(path))
    }

    /// Checks that a string configuration field is not empty.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::MissingConfiguration`] when `value` is empty.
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

    /// Checks a configuration field against `predicate`.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::InvalidConfiguration`] with `error_reason` when
    /// `predicate(value)` returns `false`.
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

// Implementations for the built-in adapters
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

#[cfg(test)]
mod tests;
