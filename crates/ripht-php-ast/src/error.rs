//! Error types returned when reading files, validating roots, or indexing PHP projects.

use std::io;
use std::path::PathBuf;

/// Explains why a project root path was rejected before indexing.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidRootReason {
    /// The supplied root path was empty (`""`).
    #[error("project root must not be empty")]
    Empty,

    /// The current working directory could not be read to resolve a relative root path.
    #[error("failed to resolve the current directory")]
    CurrentDirectory(#[source] io::Error),

    /// Canonicalizing or inspecting the root path failed (for example, it does not exist or
    /// permission was denied).
    #[error("failed to resolve project root")]
    Canonicalize(#[source] io::Error),

    /// The resolved root path exists, but it is a file or other non-directory entry.
    #[error("project root must be a directory")]
    NotDirectory,

    /// The directory at the canonical root path was swapped out before its descriptor could be
    /// opened.
    #[error("project root changed while it was being opened")]
    Replaced,
}

/// Explains why inline PHP source input in a JSON [`SourceRequest`](crate::SourceRequest) could
/// not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SourceInputError {
    /// Neither `source` (UTF-8 text) nor `source_hex` (hex-encoded bytes) was provided.
    #[error("parse_source queries require source or source_hex")]
    Missing,

    /// `source_hex` had an odd number of characters, leaving a trailing half-byte.
    #[error("source_hex must contain an even number of characters")]
    OddHexLength,

    /// `source_hex` contained a byte outside `0-9`, `a-f`, and `A-F`.
    #[error("source_hex contains a non-hex character")]
    InvalidHexDigit,
}

/// Errors returned by [`SourceEngine`](crate::SourceEngine) and project-traversal functions.
///
/// PHP syntax errors inside a parsed file are *not* returned as `SourceError` — they are
/// collected in [`ParsePayload::errors`](crate::ParsePayload::errors) and
/// `ProjectIndex::errors()` so valid parts of a file or project can still be inspected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SourceError {
    /// Project indexing was requested on a platform other than macOS or Linux.
    #[error("project source indexing supports macOS and Linux")]
    UnsupportedPlatform,

    /// Project indexing was called on a [`SourceEngine`](crate::SourceEngine) inherited across a
    /// Unix `fork`. Build a new engine in the child process instead.
    #[error(
        "source engine belongs to process {created}, but project indexing ran in process {current}"
    )]
    ForeignProcess {
        /// OS process ID that created the engine and its worker pool.
        created: u32,
        /// OS process ID attempting to index with the inherited engine.
        current: u32,
    },

    /// The project root path was empty, missing, unreadable, swapped while opening, or not a
    /// directory.
    #[error("invalid project root {}: {reason}", path.display())]
    InvalidRoot {
        /// Supplied or canonicalized root path.
        path: PathBuf,
        /// Specific reason the root was rejected.
        reason: InvalidRootReason,
    },

    /// A filesystem path contained non-UTF-8 bytes and could not be stored in UTF-8 records.
    #[error("{description} is not valid UTF-8: {}", path.display())]
    NonUtf8Path {
        /// Native filesystem path that failed UTF-8 conversion.
        path: PathBuf,
        /// Short label describing which path failed (for example, `"PHP source path"`).
        description: &'static str,
    },

    /// An internal synchronization lock inside the project index cache was poisoned after a panic
    /// in another thread.
    #[error("{resource} mutex poisoned")]
    CachePoisoned {
        /// Name of the poisoned cache mutex.
        resource: &'static str,
    },

    /// The monotonic project generation counter reached `u64::MAX` and cannot increment further.
    #[error("source generation overflow for {}", root.display())]
    GenerationOverflow {
        /// Canonical root of the project whose generation could not advance.
        root: PathBuf,
    },

    /// An OS filesystem call failed while traversing the project directory tree.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// Short description of the failing filesystem step.
        operation: &'static str,
        /// Path being opened or inspected when the error occurred.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },

    /// A path entry contained an interior NUL byte and could not be passed to POSIX `openat`/
    /// `fstatat` calls.
    #[error("project path contains a nul byte: {}", path.display())]
    PathContainsNul {
        /// Path containing the invalid NUL byte.
        path: PathBuf,
    },

    /// A path that looked like a PHP file during directory scanning was no longer a regular file
    /// when opened (for example, it was replaced by a FIFO or device).
    #[error("opened PHP source path is not a regular file: {}", path.display())]
    NotRegularFile {
        /// Path whose file type changed before reading.
        path: PathBuf,
    },

    /// Reading a PHP source file from disk failed.
    #[error("failed to read PHP source file {}: {source}", path.display())]
    SourceRead {
        /// File path that could not be read.
        path: PathBuf,
        /// Underlying OS read error.
        #[source]
        source: io::Error,
    },

    /// Inline PHP source passed through [`JsonSourceAdapter`](crate::JsonSourceAdapter) was
    /// missing or contained invalid hexadecimal.
    #[error(transparent)]
    InvalidSource(#[from] SourceInputError),
}
