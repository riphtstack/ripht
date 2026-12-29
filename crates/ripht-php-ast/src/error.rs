//! Error types returned when reading files, validating roots, or indexing PHP projects.

use std::io;
use std::path::PathBuf;

/// Explains why a project root path was rejected before indexing.
///
/// Its text holds the underlying error, so
/// [`source`](std::error::Error::source) does not return it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidRootReason {
    /// The supplied root path was empty (`""`).
    #[error("project root must not be empty")]
    Empty,

    /// The current working directory could not be read to resolve a relative root path.
    #[error("failed to resolve the current directory: {0}")]
    CurrentDirectory(io::Error),

    /// Canonicalizing or inspecting the root path failed (for example, it does not exist or
    /// permission was denied).
    #[error("failed to resolve project root: {0}")]
    Canonicalize(io::Error),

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
///
/// Its text holds the underlying error, so
/// [`source`](std::error::Error::source) does not return it.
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

    /// The revision counter of the engine reached `u64::MAX`.
    #[error("reached the maximum revision number for {}", root.display())]
    RevisionOverflow {
        /// Canonical root of the project that needed a new revision.
        root: PathBuf,
    },

    /// The project root could not be opened or listed. A directory or file below it that cannot be
    /// read is listed in `ProjectIndex::errors()` instead.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// Short description of the failing filesystem step.
        operation: &'static str,
        /// Path being opened or inspected when the error occurred.
        path: PathBuf,
        /// Underlying OS error.
        // `r#` keeps thiserror from returning it from `source()`.
        r#source: io::Error,
    },

    /// Reading a PHP source file from disk failed.
    #[error("failed to read PHP source file {}: {source}", path.display())]
    SourceRead {
        /// File path that could not be read.
        path: PathBuf,
        /// Underlying OS read error.
        r#source: io::Error,
    },

    /// Inline PHP source passed through [`JsonSourceAdapter`](crate::JsonSourceAdapter) was
    /// missing or contained invalid hexadecimal.
    #[error(transparent)]
    InvalidSource(#[from] SourceInputError),
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn a_cause_is_in_the_text_and_not_the_source() {
        let unreadable = || io::Error::other("the disk is unreadable");
        let path = || PathBuf::from("app");
        let root = |reason| SourceError::InvalidRoot {
            path: path(),
            reason,
        };
        let errors: [Box<dyn Error>; 6] = [
            InvalidRootReason::CurrentDirectory(unreadable()).into(),
            InvalidRootReason::Canonicalize(unreadable()).into(),
            root(InvalidRootReason::CurrentDirectory(unreadable())).into(),
            root(InvalidRootReason::Canonicalize(unreadable())).into(),
            SourceError::Io {
                operation: "failed to open",
                path: path(),
                source: unreadable(),
            }
            .into(),
            SourceError::SourceRead {
                path: path(),
                source: unreadable(),
            }
            .into(),
        ];

        for error in errors {
            assert!(
                error.to_string().ends_with(": the disk is unreadable"),
                "{error}"
            );
            assert!(error.source().is_none(), "{error}");
        }
    }
}
