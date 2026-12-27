//! Deterministic POSIX `ustar` archive writer used by [`ApplicationBundleBuilder`](crate::ApplicationBundleBuilder).
//!
//! Streams files in sorted order while computing both the canonical tree hash
//! and the archive SHA-256 in a single read pass. See the parent module docs
//! for the exact header layout.

use std::borrow::Cow;
use std::io::{self, Read, Write};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::{Dir, MetadataExt, OpenOptions};
#[cfg(windows)]
use cap_std::fs::{Dir, OpenOptions};
use sha2::{Digest, Sha256};

use super::digest::TreeHasher;
use super::error::{TreeIdentityError, UnarchivableReason};
use super::parent::ParentDirectory;
use super::path::{EntryKind, TreeEntry};
use super::scan::EXECUTE_BITS;

pub(super) const BLOCK_BYTES: usize = 512;
const NAME_BYTES: usize = 100;
const PREFIX_BYTES: usize = 155;
const MAX_ARCHIVED_SIZE: u64 = 0o77_777_777_777;
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const ZERO_BLOCKS: [u8; 2 * BLOCK_BYTES] = [0; 2 * BLOCK_BYTES];

pub(super) const FILE_MODE: u32 = 0o644;
pub(super) const EXECUTABLE_MODE: u32 = 0o755;
pub(super) const DIRECTORY_MODE: u32 = 0o755;

/// Digests and entry count of one written archive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeArchiveIdentity {
    /// SHA-256 of the archive bytes, lowercase hex.
    pub(crate) tar_sha256: String,
    /// Canonical tree digest of the archived tree, lowercase hex.
    pub(crate) tree_sha256: String,
    /// Directories plus files in the archive, not counting a leading member.
    pub(crate) entries: u64,
    /// Regular files in the archive, not counting a leading member.
    pub(crate) files: u64,
}

/// A file written before every tree entry and outside the tree digest.
///
/// It is a regular file at the archive root with mode `0644`. The canonical
/// tree digest never sees it, and the extractor returns its bytes instead of
/// writing it into the destination.
pub(crate) struct LeadingMember<'a> {
    /// Archive path of the member; one path component.
    pub(crate) name: &'a str,
    /// Member content.
    pub(crate) bytes: &'a [u8],
}

/// Fields of one ustar header.
pub(super) struct HeaderSpec<'a> {
    /// Full entry path; a directory path ends with `/`.
    pub(super) path: &'a [u8],
    pub(super) typeflag: u8,
    /// Permission bits; only the low twelve bits are encoded.
    pub(super) mode: u32,
    pub(super) size: u64,
    pub(super) linkname: &'a [u8],
}

/// Passes bytes through while hashing exactly what was written.
pub(super) struct DigestWriter<W> {
    inner: W,
    digest: Sha256,
}

impl<W> DigestWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
        }
    }

    pub(super) fn sha256(self) -> String {
        format!("{:x}", self.digest.finalize())
    }
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;

        self.digest.update(&buffer[..written]);

        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Writes `entries` as an archive to `out` and hashes them in one pass.
#[cfg(test)]
pub(super) fn write_entries<W: Write>(
    root: &Dir,
    entries: &[TreeEntry],
    out: W,
) -> Result<TreeArchiveIdentity, TreeIdentityError> {
    write_entries_after(root, entries, None, out)
}

/// Like [`write_entries`], with `leading` written before the first entry.
pub(super) fn write_entries_after<W: Write>(
    root: &Dir,
    entries: &[TreeEntry],
    leading: Option<&LeadingMember<'_>>,
    out: W,
) -> Result<TreeArchiveIdentity, TreeIdentityError> {
    let mut tar = DigestWriter::new(out);

    if let Some(leading) = leading {
        write_leading(&mut tar, leading)?;
    }

    let tree_sha256 = emit_tree(root, entries, Some(&mut tar))?;
    let files = entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::File { .. }))
        .count() as u64;

    Ok(TreeArchiveIdentity {
        tar_sha256: tar.sha256(),
        tree_sha256,
        entries: entries.len() as u64,
        files,
    })
}

fn write_leading<W: Write>(
    tar: &mut DigestWriter<W>,
    leading: &LeadingMember<'_>,
) -> Result<(), TreeIdentityError> {
    let size = leading.bytes.len() as u64;
    let block = encode_header(&HeaderSpec {
        path: leading.name.as_bytes(),
        typeflag: b'0',
        mode: FILE_MODE,
        size,
        linkname: b"",
    })
    .map_err(|reason| TreeIdentityError::Unarchivable {
        path: leading.name.to_owned(),
        reason,
    })?;
    let padding = (BLOCK_BYTES - (leading.bytes.len() % BLOCK_BYTES)) % BLOCK_BYTES;

    tar.write_all(&block)
        .and_then(|()| tar.write_all(leading.bytes))
        .and_then(|()| tar.write_all(&ZERO_BLOCKS[..padding]))
        .map_err(TreeIdentityError::ArchiveWrite)
}

/// Reads every file once, hashing it into the canonical digest and, when
/// `tar` is present, writing it into the archive.
pub(super) fn emit_tree<W: Write>(
    root: &Dir,
    entries: &[TreeEntry],
    mut tar: Option<&mut DigestWriter<W>>,
) -> Result<String, TreeIdentityError> {
    let mut hasher = TreeHasher::new();
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
    let mut parents = ParentDirectory::under(root);

    for entry in entries {
        hasher.begin_entry(entry);

        if let Some(tar) = tar.as_deref_mut() {
            write_header(tar, entry)?;
        }

        if let EntryKind::File { executable, size } = entry.kind {
            stream_file(
                &mut parents,
                entry,
                (executable, size),
                &mut hasher,
                tar.as_deref_mut(),
                &mut buffer,
            )?;
        }
    }

    if let Some(tar) = tar {
        tar.write_all(&ZERO_BLOCKS)
            .and_then(|()| tar.flush())
            .map_err(TreeIdentityError::ArchiveWrite)?;
    }

    Ok(hasher.finish())
}

fn write_header<W: Write>(
    tar: &mut DigestWriter<W>,
    entry: &TreeEntry,
) -> Result<(), TreeIdentityError> {
    let (typeflag, mode, size, path): (u8, u32, u64, Cow<'_, [u8]>) = match entry.kind {
        EntryKind::Directory => {
            let mut path = entry.path.clone().into_bytes();

            path.push(b'/');

            (b'5', DIRECTORY_MODE, 0, Cow::Owned(path))
        }
        EntryKind::File { executable, size } => {
            let mode = if executable {
                EXECUTABLE_MODE
            } else {
                FILE_MODE
            };

            (b'0', mode, size, Cow::Borrowed(entry.path.as_bytes()))
        }
    };
    let block = encode_header(&HeaderSpec {
        path: &path,
        typeflag,
        mode,
        size,
        linkname: b"",
    })
    .map_err(|reason| TreeIdentityError::Unarchivable {
        path: entry.path.clone(),
        reason,
    })?;

    tar.write_all(&block)
        .map_err(TreeIdentityError::ArchiveWrite)
}

#[cfg(unix)]
fn stream_file<W: Write>(
    parents: &mut ParentDirectory<'_>,
    entry: &TreeEntry,
    (executable, size): (bool, u64),
    hasher: &mut TreeHasher,
    mut tar: Option<&mut DigestWriter<W>>,
    buffer: &mut [u8],
) -> Result<(), TreeIdentityError> {
    let changed = || TreeIdentityError::ChangedDuringRead {
        path: entry.path.clone(),
    };
    let mut options = OpenOptions::new();

    options.read(true).follow(FollowSymlinks::No);

    let mut file = parents
        .of(&entry.path)
        .and_then(|(parent, name)| parent.open_with(name, &options))
        .map_err(|source| TreeIdentityError::io("open", &entry.path, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| TreeIdentityError::io("inspect", &entry.path, source))?;

    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.len() != size
        || (metadata.mode() & EXECUTE_BITS != 0) != executable
    {
        return Err(changed());
    }

    let mut remaining = size;

    while remaining > 0 {
        let chunk_len = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let chunk = &mut buffer[..chunk_len];

        file.read_exact(chunk).map_err(|source| {
            if source.kind() == io::ErrorKind::UnexpectedEof {
                changed()
            } else {
                TreeIdentityError::io("read", &entry.path, source)
            }
        })?;
        hasher.content(chunk);

        if let Some(tar) = tar.as_deref_mut() {
            tar.write_all(chunk)
                .map_err(TreeIdentityError::ArchiveWrite)?;
        }

        remaining -= chunk_len as u64;
    }

    let mut probe = [0_u8; 1];
    let grown = file
        .read(&mut probe)
        .map_err(|source| TreeIdentityError::io("read", &entry.path, source))?;

    if grown != 0 {
        return Err(changed());
    }

    if let Some(tar) = tar {
        let padding = (BLOCK_BYTES - (size % BLOCK_BYTES as u64) as usize) % BLOCK_BYTES;

        tar.write_all(&ZERO_BLOCKS[..padding])
            .map_err(TreeIdentityError::ArchiveWrite)?;
    }

    Ok(())
}

/// Streams one file as the Unix version does. Its executable flag comes from
/// its name, so only the type, link count, and size are rechecked.
#[cfg(windows)]
fn stream_file<W: Write>(
    parents: &mut ParentDirectory<'_>,
    entry: &TreeEntry,
    (_, size): (bool, u64),
    hasher: &mut TreeHasher,
    mut tar: Option<&mut DigestWriter<W>>,
    buffer: &mut [u8],
) -> Result<(), TreeIdentityError> {
    use cap_fs_ext::MetadataExt as _;

    let changed = || TreeIdentityError::ChangedDuringRead {
        path: entry.path.clone(),
    };
    let mut options = OpenOptions::new();

    options.read(true).follow(FollowSymlinks::No);

    let mut file = parents
        .of(&entry.path)
        .and_then(|(parent, name)| {
            crate::windows_file::retry_while_held(|| parent.open_with(name, &options))
        })
        .map_err(|source| TreeIdentityError::io("open", &entry.path, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| TreeIdentityError::io("inspect", &entry.path, source))?;

    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != size {
        return Err(changed());
    }

    let mut remaining = size;

    while remaining > 0 {
        let chunk_len = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let chunk = &mut buffer[..chunk_len];

        file.read_exact(chunk).map_err(|source| {
            if source.kind() == io::ErrorKind::UnexpectedEof {
                changed()
            } else {
                TreeIdentityError::io("read", &entry.path, source)
            }
        })?;
        hasher.content(chunk);

        if let Some(tar) = tar.as_deref_mut() {
            tar.write_all(chunk)
                .map_err(TreeIdentityError::ArchiveWrite)?;
        }

        remaining -= chunk_len as u64;
    }

    let mut probe = [0_u8; 1];
    let grown = file
        .read(&mut probe)
        .map_err(|source| TreeIdentityError::io("read", &entry.path, source))?;

    if grown != 0 {
        return Err(changed());
    }

    if let Some(tar) = tar {
        let padding = (BLOCK_BYTES - (size % BLOCK_BYTES as u64) as usize) % BLOCK_BYTES;

        tar.write_all(&ZERO_BLOCKS[..padding])
            .map_err(TreeIdentityError::ArchiveWrite)?;
    }

    Ok(())
}

/// Encodes one 512-byte ustar header with uid 0, gid 0, and mtime 0.
pub(super) fn encode_header(
    spec: &HeaderSpec<'_>,
) -> Result<[u8; BLOCK_BYTES], UnarchivableReason> {
    let (prefix, name) = split_path(spec.path).ok_or(UnarchivableReason::PathTooLong)?;

    if spec.linkname.len() > NAME_BYTES {
        return Err(UnarchivableReason::PathTooLong);
    }

    if spec.size > MAX_ARCHIVED_SIZE {
        return Err(UnarchivableReason::FileTooLarge);
    }

    let mut block = [0_u8; BLOCK_BYTES];

    block[..name.len()].copy_from_slice(name);
    write_octal(&mut block[100..108], u64::from(spec.mode & 0o7777));
    write_octal(&mut block[108..116], 0);
    write_octal(&mut block[116..124], 0);
    write_octal(&mut block[124..136], spec.size);
    write_octal(&mut block[136..148], 0);
    block[156] = spec.typeflag;
    block[157..157 + spec.linkname.len()].copy_from_slice(spec.linkname);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    write_octal(&mut block[329..337], 0);
    write_octal(&mut block[337..345], 0);
    block[345..345 + prefix.len()].copy_from_slice(prefix);
    seal_checksum(&mut block);

    Ok(block)
}

/// Recomputes the header checksum: six octal digits, NUL, space.
pub(super) fn seal_checksum(block: &mut [u8; BLOCK_BYTES]) {
    block[148..156].fill(b' ');

    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();

    write_octal_digits(&mut block[148..154], u64::from(sum));
    block[154] = 0;
    block[155] = b' ';
}

/// Splits a path into the ustar `(prefix, name)` fields.
///
/// A path of at most 100 bytes has no prefix. A longer path is split at the
/// first `/` that leaves a name of at most 100 bytes, and the prefix must fit
/// 155 bytes.
fn split_path(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() <= NAME_BYTES {
        return Some((&[], path));
    }

    let boundary = path
        .iter()
        .enumerate()
        .take(path.len() - 1)
        .find(|(index, byte)| **byte == b'/' && path.len() - index - 1 <= NAME_BYTES)
        .map(|(index, _)| index)?;

    (boundary <= PREFIX_BYTES).then(|| (&path[..boundary], &path[boundary + 1..]))
}

/// Writes `value` as zero-padded octal ending in a NUL terminator.
///
/// The caller guarantees the value fits the digits before the terminator.
fn write_octal(field: &mut [u8], value: u64) {
    if let Some((terminator, digits)) = field.split_last_mut() {
        *terminator = 0;
        write_octal_digits(digits, value);
    }
}

fn write_octal_digits(digits: &mut [u8], mut value: u64) {
    for slot in digits.iter_mut().rev() {
        *slot = b'0' + (value & 7) as u8;
        value >>= 3;
    }
}
