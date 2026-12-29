//! Telling whether a file or directory changed between two looks at it.

use std::fs::Metadata;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt as _;

use cap_std::fs::Metadata as CapMetadata;
#[cfg(unix)]
use cap_std::fs::MetadataExt as _;

/// What the metadata of a file or directory records at one moment.
///
/// On Windows `mode` holds the file attributes and `modified_seconds` the whole
/// last write time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileSnapshot {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) length: u64,
    pub(crate) links: u64,
    pub(crate) mode: u32,
    pub(crate) modified_seconds: i64,
    pub(crate) modified_nanoseconds: i64,
    pub(crate) changed_seconds: i64,
    pub(crate) changed_nanoseconds: i64,
}

impl FileSnapshot {
    /// Whether both describe the same file, whatever changed in it.
    pub(crate) fn is_same_file(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }

    /// The snapshot for a comparison in which the change time doesn't count.
    pub(crate) fn without_change_time(self) -> Self {
        Self {
            changed_seconds: 0,
            changed_nanoseconds: 0,
            ..self
        }
    }
}

#[cfg(unix)]
pub(crate) fn std_snapshot(metadata: &Metadata) -> FileSnapshot {
    cap_snapshot(&CapMetadata::from_just_metadata(metadata.clone()))
}

#[cfg(unix)]
pub(crate) fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

/// std exposes no file id on Windows, so the identity fields stay zero and each
/// identity check compares the volume serial number and file id of two handles.
#[cfg(windows)]
pub(crate) fn std_snapshot(metadata: &Metadata) -> FileSnapshot {
    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

/// Leaves the identity fields zero, as [`std_snapshot`] does.
#[cfg(windows)]
pub(crate) fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    use cap_std::fs::MetadataExt as _;

    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

#[cfg(windows)]
fn windows_snapshot(length: u64, attributes: u32, written: u64) -> FileSnapshot {
    FileSnapshot {
        device: 0,
        inode: 0,
        length,
        links: 0,
        mode: attributes,
        modified_seconds: written as i64,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn std_snapshot(metadata: &Metadata) -> FileSnapshot {
    cap_snapshot(&CapMetadata::from_just_metadata(metadata.clone()))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: 0,
        inode: 0,
        length: metadata.len(),
        links: 1,
        mode: 0,
        modified_seconds: 0,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}
