//! Error types returned when scanning, hashing, packing, or extracting a directory tree.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Reason a file or archive path was rejected during tree scanning or extraction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PathRefusal {
    /// The path has no bytes.
    Empty,
    /// The path starts at the filesystem root.
    Absolute,
    /// A component between separators has no bytes.
    EmptyComponent,
    /// A component is `.`.
    CurrentDirectory,
    /// A component is `..`.
    ParentDirectory,
    /// A component contains a NUL byte.
    Nul,
    /// A component contains a backslash.
    Backslash,
    /// A component is not valid UTF-8.
    NonUtf8,
    /// A component contains a byte outside ASCII.
    NonAscii,
}

impl fmt::Display for PathRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "path is empty",
            Self::Absolute => "path is absolute",
            Self::EmptyComponent => "path has an empty component",
            Self::CurrentDirectory => "path has a `.` component",
            Self::ParentDirectory => "path has a `..` component",
            Self::Nul => "path contains a NUL byte",
            Self::Backslash => "path contains a backslash",
            Self::NonUtf8 => "path is not valid UTF-8",
            Self::NonAscii => "path contains a non-ASCII byte",
        })
    }
}

/// File or archive entry type that is neither a regular single-link file nor a
/// directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum UnsupportedKind {
    /// Symbolic link.
    Symlink,
    /// Regular file with more than one hard link, or a hardlink archive entry.
    HardLink,
    /// Character device.
    CharacterDevice,
    /// Block device.
    BlockDevice,
    /// Named pipe.
    Fifo,
    /// Unix domain socket.
    Socket,
    /// Sparse file archive entry.
    Sparse,
    /// Contiguous file archive entry.
    Contiguous,
    /// Archive entry type byte with no supported meaning.
    Other(u8),
    /// File type the platform reports but this crate does not recognize.
    Unknown,
}

impl fmt::Display for UnsupportedKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => formatter.write_str("symbolic link"),
            Self::HardLink => formatter.write_str("hard link"),
            Self::CharacterDevice => formatter.write_str("character device"),
            Self::BlockDevice => formatter.write_str("block device"),
            Self::Fifo => formatter.write_str("fifo"),
            Self::Socket => formatter.write_str("socket"),
            Self::Sparse => formatter.write_str("sparse file"),
            Self::Contiguous => formatter.write_str("contiguous file"),
            Self::Other(byte) => write!(formatter, "entry type 0x{byte:02x}"),
            Self::Unknown => formatter.write_str("unrecognized file type"),
        }
    }
}

/// Which configured size or count limit was exceeded while scanning or
/// extracting a tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TreeLimit {
    /// Maximum total entry count (`max_entries`).
    Entries,
    /// Maximum directory nesting depth (`max_depth`).
    Depth,
    /// Maximum single-file size in bytes (`max_file_bytes`).
    FileBytes,
    /// Maximum combined file bytes (`max_total_bytes`).
    TotalBytes,
    /// Maximum total archive stream bytes (`max_total_bytes` plus per-entry
    /// tar framing and leading member allowance).
    ///
    /// Caps the input stream before the tar parser can buffer oversized
    /// long-name or PAX headers in memory.
    ArchiveBytes,
}

impl fmt::Display for TreeLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Entries => "entry count",
            Self::Depth => "path depth",
            Self::FileBytes => "file size",
            Self::TotalBytes => "total size",
            Self::ArchiveBytes => "archive size",
        })
    }
}

/// Reason a valid directory entry cannot fit in a deterministic POSIX `ustar`
/// archive header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum UnarchivableReason {
    /// The path cannot be split into a ustar prefix (<= 155 bytes) and name (<= 100 bytes).
    PathTooLong,
    /// The file size exceeds the 11-digit octal limit (~8 GiB) of a ustar header.
    FileTooLarge,
}

impl fmt::Display for UnarchivableReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::PathTooLong => "path does not fit the ustar prefix and name fields",
            Self::FileTooLarge => "file size does not fit the ustar size field",
        })
    }
}

/// Errors returned while scanning, hashing, archiving, or extracting a
/// directory tree.
#[derive(Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum TreeIdentityError {
    /// A filesystem operation failed.
    #[displaydoc("failed to {operation} {path}: {source}")]
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The path the operation named.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },

    /// The scan or extraction root is not a plain directory.
    #[displaydoc("{path} is not a plain directory")]
    UnsafeRoot {
        /// The refused root.
        path: PathBuf,
    },

    /// An entry is neither a regular file nor a directory.
    #[displaydoc("unsupported {kind} at {path:?}")]
    UnsupportedEntry {
        /// The entry path.
        path: String,
        /// What the entry is.
        kind: UnsupportedKind,
    },

    /// A path or path component is refused.
    #[displaydoc("invalid path {path:?}: {reason}")]
    InvalidPath {
        /// The refused path.
        path: String,
        /// Why it is refused.
        reason: PathRefusal,
    },

    /// Two paths differ only by ASCII case.
    #[displaydoc("path {path:?} differs from {existing:?} only by case")]
    CaseCollision {
        /// The later path.
        path: String,
        /// The path already listed.
        existing: String,
    },

    /// The same path is listed twice.
    #[displaydoc("duplicate entry {path:?}")]
    DuplicateEntry {
        /// The repeated path.
        path: String,
    },

    /// An entry's parent directory is not listed before it.
    #[displaydoc("entry {path:?} has no listed parent directory")]
    MissingParent {
        /// The entry path.
        path: String,
    },

    /// A directory archive entry declares content.
    #[displaydoc("directory entry {path:?} carries content")]
    DirectoryWithContent {
        /// The directory path.
        path: String,
    },

    /// An input exceeds a configured bound.
    #[displaydoc("{limit} limit of {maximum} exceeded at {path:?}")]
    LimitExceeded {
        /// The bound that was exceeded.
        limit: TreeLimit,
        /// The configured maximum.
        maximum: u64,
        /// The entry that crossed the bound.
        path: String,
    },

    /// A file changed between the scan and the read.
    #[displaydoc("{path:?} changed while it was read")]
    ChangedDuringRead {
        /// The file path.
        path: String,
    },

    /// A valid tree cannot be represented as a ustar archive.
    #[displaydoc("cannot archive {path:?}: {reason}")]
    Unarchivable {
        /// The entry path.
        path: String,
        /// Why the entry does not fit.
        reason: UnarchivableReason,
    },

    /// The archive stream is unreadable or malformed.
    #[displaydoc("cannot read archive: {0}")]
    ArchiveRead(io::Error),

    /// The archive output stream refused a write.
    #[displaydoc("cannot write archive: {0}")]
    ArchiveWrite(io::Error),

    /// The archive ends inside an entry's content.
    #[displaydoc("archive ends inside the content of {path:?}")]
    TruncatedEntry {
        /// The entry path.
        path: String,
    },

    /// The archive lacks the two zero blocks that end it.
    #[displaydoc("archive has no end-of-archive marker")]
    MissingTerminator,

    /// The archive has non-zero or excessive data after its end marker.
    #[displaydoc("archive has data after its end-of-archive marker")]
    TrailingData,

    /// The extraction destination already contains entries.
    #[displaydoc("extraction destination {path} is not empty")]
    DestinationNotEmpty {
        /// The destination directory.
        path: PathBuf,
    },

    /// The extracted tree does not have the expected canonical digest.
    #[displaydoc("tree digest mismatch: expected {expected}, found {actual}")]
    DigestMismatch {
        /// The digest the caller required.
        expected: String,
        /// The digest of the extracted tree.
        actual: String,
    },

    /// The tree changed between its digest pass and its archive pass.
    #[displaydoc(
        "tree changed while it was archived: digest was {expected}, archived tree is {actual}"
    )]
    TreeChanged {
        /// The digest taken before archiving.
        expected: String,
        /// The digest of the bytes that were archived.
        actual: String,
    },

    /// The archive's first entry is not the required leading member.
    #[displaydoc("archive does not start with the member {name:?}")]
    LeadingMemberMissing {
        /// The required member name.
        name: String,
    },

    /// The leading member declares more content than the caller allows.
    #[displaydoc("leading member {name:?} is larger than {maximum} bytes")]
    LeadingMemberTooLarge {
        /// The member name.
        name: String,
        /// The configured maximum.
        maximum: u64,
    },

    /// A tree entry uses the path reserved for the archive's leading member.
    #[displaydoc("path {path:?} is reserved for the archive's leading member")]
    ReservedPath {
        /// The reserved path.
        path: String,
    },

    /// Extraction failed and its partial output could not be removed.
    #[displaydoc("{cause}; removing partial output also failed: {cleanup}")]
    CleanupFailed {
        /// The extraction failure.
        cause: Box<TreeIdentityError>,
        /// The failure to remove the partial output.
        cleanup: io::Error,
    },
}

impl std::error::Error for TreeIdentityError {}

impl TreeIdentityError {
    pub(super) fn io(operation: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            source,
        }
    }
}
