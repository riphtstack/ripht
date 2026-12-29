//! Errors returned while locating or reading a PHP project on disk.

use std::io;
use std::path::PathBuf;

/// An error returned while locating a Composer project, reading
/// `composer.json`, or validating entrypoint discovery paths.
///
/// Its text holds the underlying error, so
/// [`source`](std::error::Error::source) does not return it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    /// [`std::env::current_dir`] failed while resolving a relative path.
    #[error("failed to resolve the current directory: {0}")]
    ResolveCurrentDirectory(io::Error),

    /// The target project path does not exist or could not be canonicalized.
    #[error("failed to resolve project path {path}: {source}")]
    ResolveProjectPath {
        /// The requested path after joining it with the working directory.
        path: PathBuf,
        /// The underlying I/O error.
        // `r#` keeps thiserror from returning it from `source()`.
        r#source: io::Error,
    },

    /// The requested project path exists, but it is a file rather than a
    /// directory.
    #[error("project path is not a directory: {}", dunce::simplified(path).display())]
    ProjectPathNotDirectory {
        /// The resolved path that was not a directory.
        path: PathBuf,
    },

    /// A supplied directory path contained an embedded NUL (`\0`) byte.
    #[error("project path contains a NUL byte")]
    PathContainsNul {
        /// The rejected path.
        path: PathBuf,
    },

    /// A located `composer.json` file could not be read from disk.
    #[error("failed to read {}: {source}", dunce::simplified(path).display())]
    ReadComposer {
        /// Path to the `composer.json` file.
        path: PathBuf,
        /// The underlying I/O error.
        r#source: io::Error,
    },

    /// A located `composer.json` file was not valid JSON.
    #[error("invalid {}: {source}", dunce::simplified(path).display())]
    InvalidComposer {
        /// Path to the malformed `composer.json` file.
        path: PathBuf,
        /// The JSON parsing error.
        r#source: serde_json::Error,
    },

    /// Walking up from the starting directory reached the filesystem root
    /// without finding a `composer.json` file.
    #[error("no composer.json found at or above {}", dunce::simplified(path).display())]
    ProjectNotFound {
        /// The canonical directory where the search began.
        path: PathBuf,
    },

    /// A path passed to [`EntrypointPolicy::try_new`](crate::EntrypointPolicy::try_new)
    /// was empty, absolute, or traversed above the project root with `..`.
    #[error("project-relative path must stay below the project root: {path}")]
    InvalidProjectRelativePath {
        /// The rejected candidate path.
        path: PathBuf,
    },

    /// A path passed to [`EntrypointPolicy::try_new`](crate::EntrypointPolicy::try_new)
    /// contained non-UTF-8 bytes.
    #[error("entrypoint path is not valid UTF-8")]
    InvalidEntrypointPathEncoding {
        /// The rejected candidate path.
        path: PathBuf,
    },

    /// A path passed to [`EntrypointPolicy::try_new`](crate::EntrypointPolicy::try_new)
    /// contained an embedded NUL (`\0`) byte.
    #[error("entrypoint path contains a NUL byte")]
    EntrypointPathContainsNul {
        /// The rejected candidate path.
        path: PathBuf,
    },
}
