use std::io;
use std::path::PathBuf;

/// A failure while locating or reading a PHP application.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    /// The process current directory could not be resolved.
    #[error("failed to resolve current directory {path}: {source}")]
    ResolveCurrentDirectory {
        /// The current directory supplied by the caller.
        path: PathBuf,
        /// The filesystem failure.
        #[source]
        source: io::Error,
    },

    /// The requested project path could not be resolved.
    #[error("failed to resolve project path {path}: {source}")]
    ResolveProjectPath {
        /// The requested path after resolving it against the current directory.
        path: PathBuf,
        /// The filesystem failure.
        #[source]
        source: io::Error,
    },

    /// The current directory resolved successfully but was not a directory.
    #[error("current directory is not a directory: {path}")]
    CurrentDirectoryNotDirectory {
        /// The resolved current-directory path.
        path: PathBuf,
    },

    /// A requested project path resolved successfully but was not a directory.
    #[error("project path is not a directory: {path}")]
    ProjectPathNotDirectory {
        /// The resolved project path.
        path: PathBuf,
    },

    /// A project path contained an embedded NUL byte.
    #[error("project path contains a NUL byte")]
    PathContainsNul {
        /// The invalid path.
        path: PathBuf,
    },

    /// A selected Composer manifest could not be read.
    #[error("failed to read {path}: {source}")]
    ReadComposer {
        /// The Composer manifest path.
        path: PathBuf,
        /// The filesystem failure.
        #[source]
        source: io::Error,
    },

    /// A selected Composer manifest was not valid JSON.
    #[error("invalid {path}: {source}")]
    InvalidComposer {
        /// The Composer manifest path.
        path: PathBuf,
        /// The JSON parsing failure.
        #[source]
        source: serde_json::Error,
    },

    /// No Composer project exists at or above the searched directory.
    #[error("no composer.json found at or above {path}")]
    ProjectNotFound {
        /// The directory where the search started.
        path: PathBuf,
    },

    /// A caller-supplied project-relative path was empty or escaped its root.
    #[error("project-relative path must stay below the project root: {path}")]
    InvalidProjectRelativePath {
        /// The invalid path.
        path: PathBuf,
    },

    /// An entrypoint-policy path was not valid UTF-8.
    #[error("entrypoint path is not valid UTF-8")]
    InvalidEntrypointPathEncoding {
        /// The invalid path.
        path: PathBuf,
    },

    /// An entrypoint-policy path contained an embedded NUL byte.
    #[error("entrypoint path contains a NUL byte")]
    EntrypointPathContainsNul {
        /// The invalid path.
        path: PathBuf,
    },
}
