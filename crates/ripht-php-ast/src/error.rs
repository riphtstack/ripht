use std::io;
use std::path::PathBuf;

/// Why a project root could not become a stable indexing root.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidRootReason {
    /// The caller supplied an empty path.
    #[error("project root must not be empty")]
    Empty,

    /// The current working directory could not be resolved for a relative root.
    #[error("failed to resolve the current directory")]
    CurrentDirectory(#[source] io::Error),

    /// The root could not be canonicalized.
    #[error("failed to resolve project root")]
    Canonicalize(#[source] io::Error),

    /// The canonical path does not name a directory.
    #[error("project root must be a directory")]
    NotDirectory,

    /// The canonical directory changed before its descriptor was opened.
    #[error("project root changed while it was being opened")]
    Replaced,
}

/// Why source bytes supplied through the JSON compatibility adapter were invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SourceInputError {
    /// Neither UTF-8 source nor hexadecimal source bytes were supplied.
    #[error("parse_source queries require source or source_hex")]
    Missing,

    /// The hexadecimal representation had an incomplete final byte.
    #[error("source_hex must contain an even number of characters")]
    OddHexLength,

    /// The hexadecimal representation contained a character outside `0-9a-fA-F`.
    #[error("source_hex contains a non-hex character")]
    InvalidHexDigit,
}

/// A source-intelligence operation failed before it could produce a typed result.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SourceError {
    /// Project indexing is unavailable on the current target.
    #[error("project source indexing supports macOS and Linux")]
    UnsupportedPlatform,

    /// Project indexing was attempted through an engine inherited across `fork`.
    #[error(
        "source engine belongs to process {created}, but project indexing ran in process {current}"
    )]
    ForeignProcess {
        /// The process that constructed the engine and its worker pool.
        created: u32,
        /// The process attempting to use the inherited engine.
        current: u32,
    },

    /// The project root is empty, missing, unreadable, replaced, or not a directory.
    #[error("invalid project root {}: {reason}", path.display())]
    InvalidRoot {
        /// The caller-supplied or canonical root path.
        path: PathBuf,
        /// The exact reason the root was refused.
        reason: InvalidRootReason,
    },

    /// A path cannot be represented by the UTF-8 compatibility protocol.
    #[error("{description} is not valid UTF-8: {}", path.display())]
    NonUtf8Path {
        /// The native path that could not be published.
        path: PathBuf,
        /// The role the path has in the operation.
        description: &'static str,
    },

    /// A cache or same-project gate mutex was poisoned.
    #[error("{resource} mutex poisoned")]
    CachePoisoned {
        /// The exact synchronization resource that was poisoned.
        resource: &'static str,
    },

    /// The source generation counter cannot advance without wrapping.
    #[error("source generation overflow for {}", root.display())]
    GenerationOverflow {
        /// The project whose next generation could not be allocated.
        root: PathBuf,
    },

    /// A filesystem operation failed during project traversal.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The exact path involved.
        path: PathBuf,
        /// The operating-system error returned for the operation.
        #[source]
        source: io::Error,
    },

    /// A filesystem name could not be passed to descriptor-relative APIs.
    #[error("project path contains a nul byte: {}", path.display())]
    PathContainsNul {
        /// The exact path containing the invalid component.
        path: PathBuf,
    },

    /// A path inspected as a source file changed to another filesystem object.
    #[error("opened PHP source path is not a regular file: {}", path.display())]
    NotRegularFile {
        /// The source path that changed type.
        path: PathBuf,
    },

    /// A standalone PHP source file could not be read.
    #[error("failed to read PHP source file {}: {source}", path.display())]
    SourceRead {
        /// The requested source file.
        path: PathBuf,
        /// The operating-system read error.
        #[source]
        source: io::Error,
    },

    /// Source bytes supplied through the compatibility adapter were malformed.
    #[error(transparent)]
    InvalidSource(#[from] SourceInputError),
}
