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
    /// An error produced by [`WebRequest`].
    Web(WebRequestError),
    /// An error produced by [`CliRequest`].
    Cli(CliRequestError),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
/// can accept either request style through a single bound.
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
    /// Returns [`AdapterError::Web`] or [`AdapterError::Cli`] with the builder's
    /// own error, such as [`WebRequestError::ScriptNotFound`] or
    /// [`CliRequestError::ScriptNotFound`] when `script_path` does not exist.
    fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, AdapterError>;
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
