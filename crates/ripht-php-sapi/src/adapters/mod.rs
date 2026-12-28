//! [`WebRequest`] builds an HTTP request (method, URI, headers, cookies, and
//! body mapped into `$_SERVER`, `$_GET`, `$_COOKIE`, `$_POST`, and
//! `php://input`). [`CliRequest`] builds a command-line invocation matching
//! `php script.php args...` with byte-exact `$argv`. With the `http` feature
//! enabled, [`from_http_parts`] and [`from_http_request`] convert `http`-crate
//! requests directly into an [`ExecutionContext`](crate::ExecutionContext).

/// Command-line request and PHP CLI command builders (`$argv`, `php://input`, `-r`, `-l`, `-i`).
pub mod cli;
/// HTTP request builders (`$_SERVER`, `$_GET`, `$_POST`, `$_COOKIE`, `php://input`) and `http`-crate helpers.
pub mod web;

pub use cli::{CliCommand, CliLineAction, CliRequest, CliRequestError};
pub use web::{InvalidMethod, Method, WebRequest, WebRequestError};

#[cfg(feature = "http")]
pub use web::{from_http_parts, from_http_request};

#[cfg(test)]
mod tests;
