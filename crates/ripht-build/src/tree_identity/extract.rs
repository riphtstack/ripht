//! Hostile-safe archive extraction.
//!
//! The extractor walks `tar::Archive::entries` and validates every entry
//! itself. It never calls `Archive::unpack` or `Entry::unpack_in`, because
//! `unpack_in` silently skips entries whose path contains `..`.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt, Permissions};
use tar::{Archive, Entry, EntryType};

use super::archive::{BLOCK_BYTES, DIRECTORY_MODE, EXECUTABLE_MODE, FILE_MODE};
use super::error::{TreeIdentityError, UnsupportedKind};
use super::path::{EntryKind, PathRegistry, TreeEntry, parse_archive_path};
use super::scan::{EXECUTE_BITS, open_directory};
use super::{Budget, TreeLimits, digest_directory};

const COPY_BUFFER_BYTES: usize = 64 * 1024;
const MAX_TRAILING_BYTES: u64 = 1024 * 1024;

/// A tree written by an extraction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedTree {
    /// Canonical digest of the destination directory after extraction.
    pub(crate) tree_sha256: String,
    /// Directories plus files extracted, not counting a leading member.
    pub(crate) entries: u64,
    /// Regular files extracted, not counting a leading member.
    pub(crate) files: u64,
}

/// A member the archive must start with; it is returned, not extracted.
pub(crate) struct LeadingSpec<'a> {
    /// Archive path of the member; one path component.
    pub(crate) name: &'a str,
    /// Largest content the member may declare, in bytes.
    pub(crate) max_bytes: u64,
}

/// What the entries of an archive contributed.
struct Unpacked {
    entries: u64,
    files: u64,
    leading: Option<Vec<u8>>,
}

impl ExtractedTree {
    /// Fails with [`TreeIdentityError::DigestMismatch`] unless the extracted
    /// tree has the `expected` canonical digest.
    pub(crate) fn require_tree_sha256(&self, expected: &str) -> Result<(), TreeIdentityError> {
        if self.tree_sha256 == expected {
            Ok(())
        } else {
            Err(TreeIdentityError::DigestMismatch {
                expected: expected.to_owned(),
                actual: self.tree_sha256.clone(),
            })
        }
    }
}

/// Extracts `archive` into the empty directory `destination`.
///
/// The result carries the canonical digest of what was written. On any
/// failure everything written into `destination` is removed and the typed
/// error is returned.
pub(crate) fn extract_archive<R: Read>(
    archive: R,
    destination: &Path,
    limits: &TreeLimits,
) -> Result<ExtractedTree, TreeIdentityError> {
    extract(archive, destination, limits, None, None).map(|(_, tree)| tree)
}

/// Like [`extract_archive`] for an archive that starts with `leading`.
///
/// The leading member's content is returned and is never written into
/// `destination` or counted in the extracted tree. Its path stays reserved, so
/// a later entry with the same path, or the same path in another case, is
/// refused. An archive whose first entry is anything else fails with
/// [`TreeIdentityError::LeadingMemberMissing`].
pub(crate) fn extract_archive_with_leading<R: Read>(
    archive: R,
    destination: &Path,
    limits: &TreeLimits,
    leading: &LeadingSpec<'_>,
) -> Result<(Vec<u8>, ExtractedTree), TreeIdentityError> {
    let (bytes, tree) = extract(archive, destination, limits, Some(leading), None)?;

    Ok((bytes.unwrap_or_default(), tree))
}

/// Like [`extract_archive`], and also removes the output and returns
/// [`TreeIdentityError::DigestMismatch`] when the written tree does not have
/// the `expected` canonical digest.
pub(crate) fn extract_archive_expecting<R: Read>(
    archive: R,
    destination: &Path,
    limits: &TreeLimits,
    expected_tree_sha256: &str,
) -> Result<ExtractedTree, TreeIdentityError> {
    extract(
        archive,
        destination,
        limits,
        None,
        Some(expected_tree_sha256),
    )
    .map(|(_, tree)| tree)
}

/// Reads only the leading member of `archive`, without extracting anything.
///
/// Fails with [`TreeIdentityError::LeadingMemberMissing`] when the first entry
/// is not that member.
pub(crate) fn read_leading_member<R: Read>(
    archive: R,
    spec: &LeadingSpec<'_>,
) -> Result<Vec<u8>, TreeIdentityError> {
    let mut archive = Archive::new(archive);
    let mut entries = archive.entries().map_err(TreeIdentityError::ArchiveRead)?;
    let mut first = match entries.next() {
        Some(entry) => entry.map_err(TreeIdentityError::ArchiveRead)?,
        None => {
            return Err(TreeIdentityError::LeadingMemberMissing {
                name: spec.name.to_owned(),
            });
        }
    };

    read_leading_bytes(&mut first, spec)
}

fn read_leading_bytes<R: Read>(
    entry: &mut Entry<'_, R>,
    spec: &LeadingSpec<'_>,
) -> Result<Vec<u8>, TreeIdentityError> {
    if !entry.header().entry_type().is_file() || *entry.path_bytes() != *spec.name.as_bytes() {
        return Err(TreeIdentityError::LeadingMemberMissing {
            name: spec.name.to_owned(),
        });
    }

    let size = entry.size();

    if size > spec.max_bytes {
        return Err(TreeIdentityError::LeadingMemberTooLarge {
            name: spec.name.to_owned(),
            maximum: spec.max_bytes,
        });
    }

    let mut bytes = Vec::new();

    entry
        .by_ref()
        .take(size)
        .read_to_end(&mut bytes)
        .map_err(TreeIdentityError::ArchiveRead)?;

    if bytes.len() as u64 != size {
        return Err(TreeIdentityError::TruncatedEntry {
            path: spec.name.to_owned(),
        });
    }

    Ok(bytes)
}

fn extract<R: Read>(
    archive: R,
    destination: &Path,
    limits: &TreeLimits,
    leading: Option<&LeadingSpec<'_>>,
    expected: Option<&str>,
) -> Result<(Option<Vec<u8>>, ExtractedTree), TreeIdentityError> {
    let root = open_directory(destination)?;

    require_empty(&root, destination)?;

    match extract_into(archive, &root, destination, limits, leading, expected) {
        Ok(tree) => Ok(tree),
        Err(cause) => match clear_directory(&root) {
            Ok(()) => Err(cause),
            Err(cleanup) => Err(TreeIdentityError::CleanupFailed {
                cause: Box::new(cause),
                cleanup,
            }),
        },
    }
}

fn extract_into<R: Read>(
    archive: R,
    root: &Dir,
    destination: &Path,
    limits: &TreeLimits,
    leading: Option<&LeadingSpec<'_>>,
    expected: Option<&str>,
) -> Result<(Option<Vec<u8>>, ExtractedTree), TreeIdentityError> {
    let unpacked = unpack_entries(archive, root, destination, limits, leading)?;
    let tree = ExtractedTree {
        tree_sha256: digest_directory(root, limits)?,
        entries: unpacked.entries,
        files: unpacked.files,
    };

    if let Some(expected) = expected {
        tree.require_tree_sha256(expected)?;
    }

    Ok((unpacked.leading, tree))
}

fn require_empty(root: &Dir, destination: &Path) -> Result<(), TreeIdentityError> {
    let mut entries = root
        .entries()
        .map_err(|source| TreeIdentityError::io("read", destination, source))?;

    match entries.next() {
        None => Ok(()),
        Some(Ok(_)) => Err(TreeIdentityError::DestinationNotEmpty {
            path: destination.to_path_buf(),
        }),
        Some(Err(source)) => Err(TreeIdentityError::io("read", destination, source)),
    }
}

fn clear_directory(root: &Dir) -> io::Result<()> {
    let entries = root.entries()?.collect::<io::Result<Vec<_>>>()?;

    for entry in entries {
        let name = entry.file_name();

        if entry.file_type()?.is_dir() {
            root.remove_dir_all(&name)?;
        } else {
            root.remove_file(&name)?;
        }
    }

    Ok(())
}

fn unpack_entries<R: Read>(
    reader: R,
    root: &Dir,
    destination: &Path,
    limits: &TreeLimits,
    leading: Option<&LeadingSpec<'_>>,
) -> Result<Unpacked, TreeIdentityError> {
    let mut unpacker = Unpacker {
        root,
        destination,
        registry: PathRegistry::new(),
        budget: Budget::new(limits),
        buffer: vec![0_u8; COPY_BUFFER_BYTES],
        count: 0,
        files: 0,
    };
    let mut archive = Archive::new(reader);
    let mut leading_bytes = None;

    {
        let entries = archive.entries().map_err(TreeIdentityError::ArchiveRead)?;

        for (index, entry) in entries.enumerate() {
            let mut entry = entry.map_err(TreeIdentityError::ArchiveRead)?;

            match leading {
                Some(spec) if index == 0 => {
                    leading_bytes = Some(unpacker.take_leading(&mut entry, spec)?);
                }
                _ => unpacker.unpack(&mut entry)?,
            }
        }
    }

    if let Some(spec) = leading
        && leading_bytes.is_none()
    {
        return Err(TreeIdentityError::LeadingMemberMissing {
            name: spec.name.to_owned(),
        });
    }

    require_terminator(archive.into_inner())?;

    Ok(Unpacked {
        entries: unpacker.count,
        files: unpacker.files,
        leading: leading_bytes,
    })
}

/// Requires the zero blocks that end a well-formed archive.
///
/// The entry iterator consumes the first zero block; a second must follow.
/// Anything after it must be zero padding.
fn require_terminator<R: Read>(mut reader: R) -> Result<(), TreeIdentityError> {
    let mut chunk = [0_u8; 4096];
    let mut total = 0_u64;

    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(source) if source.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(TreeIdentityError::ArchiveRead(source)),
        };

        total += read as u64;

        if total > MAX_TRAILING_BYTES || chunk[..read].iter().any(|byte| *byte != 0) {
            return Err(TreeIdentityError::TrailingData);
        }
    }

    if total < BLOCK_BYTES as u64 {
        return Err(TreeIdentityError::MissingTerminator);
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum EntryClass {
    Directory,
    File,
}

fn classify(entry_type: EntryType) -> Result<EntryClass, UnsupportedKind> {
    if entry_type.is_file() {
        Ok(EntryClass::File)
    } else if entry_type.is_dir() {
        Ok(EntryClass::Directory)
    } else if entry_type.is_hard_link() {
        Err(UnsupportedKind::HardLink)
    } else if entry_type.is_symlink() {
        Err(UnsupportedKind::Symlink)
    } else if entry_type.is_character_special() {
        Err(UnsupportedKind::CharacterDevice)
    } else if entry_type.is_block_special() {
        Err(UnsupportedKind::BlockDevice)
    } else if entry_type.is_fifo() {
        Err(UnsupportedKind::Fifo)
    } else if entry_type.is_gnu_sparse() {
        Err(UnsupportedKind::Sparse)
    } else if entry_type.is_contiguous() {
        Err(UnsupportedKind::Contiguous)
    } else {
        Err(UnsupportedKind::Other(entry_type.as_byte()))
    }
}

struct Unpacker<'a> {
    root: &'a Dir,
    destination: &'a Path,
    registry: PathRegistry,
    budget: Budget<'a>,
    buffer: Vec<u8>,
    count: u64,
    files: u64,
}

impl Unpacker<'_> {
    fn take_leading<R: Read>(
        &mut self,
        entry: &mut Entry<'_, R>,
        spec: &LeadingSpec<'_>,
    ) -> Result<Vec<u8>, TreeIdentityError> {
        let bytes = read_leading_bytes(entry, spec)?;

        self.registry.register(TreeEntry {
            path: spec.name.to_owned(),
            kind: EntryKind::File {
                executable: false,
                size: bytes.len() as u64,
            },
        })?;

        Ok(bytes)
    }

    fn unpack<R: Read>(&mut self, entry: &mut Entry<'_, R>) -> Result<(), TreeIdentityError> {
        let raw_path = entry.path_bytes().into_owned();
        let class = classify(entry.header().entry_type()).map_err(|kind| {
            TreeIdentityError::UnsupportedEntry {
                path: String::from_utf8_lossy(&raw_path).into_owned(),
                kind,
            }
        })?;

        match class {
            EntryClass::Directory => {
                let path = parse_archive_path(&raw_path, true)?;

                if entry.size() != 0 {
                    return Err(TreeIdentityError::DirectoryWithContent { path });
                }

                self.budget.admit(&path, None)?;
                self.registry.register(TreeEntry {
                    path: path.clone(),
                    kind: EntryKind::Directory,
                })?;
                self.create_directory(&path)?;
            }
            EntryClass::File => {
                let path = parse_archive_path(&raw_path, false)?;
                let size = entry.size();
                let mode = entry
                    .header()
                    .mode()
                    .map_err(TreeIdentityError::ArchiveRead)?;
                let executable = mode & EXECUTE_BITS != 0;

                self.budget.admit(&path, Some(size))?;
                self.registry.register(TreeEntry {
                    path: path.clone(),
                    kind: EntryKind::File { executable, size },
                })?;
                self.create_file(entry, &path, executable, size)?;
                self.files += 1;
            }
        }

        self.count += 1;

        Ok(())
    }

    fn create_directory(&self, path: &str) -> Result<(), TreeIdentityError> {
        let mut builder = DirBuilder::new();

        builder.mode(DIRECTORY_MODE);

        self.root
            .create_dir_with(path, &builder)
            .map_err(|source| self.io("create directory", path, source))?;
        self.root
            .set_permissions(path, permissions(DIRECTORY_MODE))
            .map_err(|source| self.io("set permissions of", path, source))
    }

    fn create_file<R: Read>(
        &mut self,
        entry: &mut Entry<'_, R>,
        path: &str,
        executable: bool,
        size: u64,
    ) -> Result<(), TreeIdentityError> {
        let mut options = OpenOptions::new();

        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .follow(FollowSymlinks::No);

        let mut file = self
            .root
            .open_with(path, &options)
            .map_err(|source| self.io("create", path, source))?;
        let mut remaining = size;

        while remaining > 0 {
            let chunk_len = self
                .buffer
                .len()
                .min(usize::try_from(remaining).unwrap_or(usize::MAX));
            let read = entry
                .read(&mut self.buffer[..chunk_len])
                .map_err(TreeIdentityError::ArchiveRead)?;

            if read == 0 {
                return Err(TreeIdentityError::TruncatedEntry {
                    path: path.to_owned(),
                });
            }

            file.write_all(&self.buffer[..read])
                .map_err(|source| self.io("write", path, source))?;
            remaining -= read as u64;
        }

        let mode = if executable {
            EXECUTABLE_MODE
        } else {
            FILE_MODE
        };

        file.set_permissions(permissions(mode))
            .map_err(|source| self.io("set permissions of", path, source))
    }

    fn io(&self, operation: &'static str, path: &str, source: io::Error) -> TreeIdentityError {
        TreeIdentityError::io(operation, self.destination.join(path), source)
    }
}

fn permissions(mode: u32) -> Permissions {
    Permissions::from_std(fs::Permissions::from_mode(mode))
}
