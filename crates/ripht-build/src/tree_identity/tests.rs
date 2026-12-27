//! Unit tests for tree identity, archive writing, and hostile extraction.
//!
//! Golden vectors were computed by an independent implementation of the byte
//! layouts in the parent module documentation, not by this module.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use super::archive::{BLOCK_BYTES, HeaderSpec, encode_header, seal_checksum, write_entries};
use super::path::{PathRegistry, parse_archive_path, validate_component};
use super::scan::{open_directory, scan_tree, unsupported_kind};
use super::*;
use crate::rename_noreplace::rename_directory_noreplace;

const GOLDEN_TREE_SHA256: &str = "75406549495bc316d1064f1bf4073c116797618720fabfa4c52055ed49f84813";
const GOLDEN_TAR_SHA256: &str = "53ebc36a2e2ce239cd00025f1418fa1e609fb648e4adfc2e1443fc998e185b1b";
const GOLDEN_TAR_BYTES: usize = 5632;
const LONG_TREE_SHA256: &str = "1037b10e6446e21380e5e9f11d84b6b491992740678b5dc3897211ffaedfe8e3";
const LONG_TAR_SHA256: &str = "9d6d65bdcf9a2e88101d479bc1384a4333a3f12fab0bbced24ea194504c22feb";
const LONG_TAR_BYTES: usize = 3072;

const LIMITS: TreeLimits = TreeLimits {
    max_entries: 1_000,
    max_depth: 16,
    max_file_bytes: 1 << 20,
    max_total_bytes: 8 << 20,
};

static TEST_DIRECTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let sequence = TEST_DIRECTORY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ripht-tree-identity-{label}-{}-{sequence}",
            std::process::id(),
        ));

        fs::create_dir(&path).unwrap();

        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = make_tree_writable(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    }

    Ok(())
}

fn make_tree_read_only(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_read_only(&entry?.path())?;
        }
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() & !0o222);
    fs::set_permissions(path, permissions)
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn write_file(root: &Path, relative: &str, content: &[u8], mode: u32) {
    let path = root.join(relative);

    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    set_mode(&path, mode);
}

fn names(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// The fixed tree behind the golden vectors.
fn build_golden(root: &Path) {
    write_file(root, "top.txt", b"top", 0o644);
    write_file(root, "docs/readme.txt", b"hello\n", 0o644);
    write_file(root, "bin/run", b"#!/bin/sh\nexit 0\n", 0o755);
    fs::create_dir(root.join("empty")).unwrap();
}

fn long_component(letter: char) -> String {
    letter.to_string().repeat(60)
}

/// `a*60/b*60/c*60[/d*60]` with a file at the deepest level.
fn build_long(root: &Path, levels: usize) {
    let mut relative = String::new();

    for level in 0..levels - 1 {
        relative.push_str(&long_component((b'a' + level as u8) as char));
        relative.push('/');
    }

    relative.push_str(&long_component((b'a' + (levels - 1) as u8) as char));
    write_file(root, &relative, b"long\n", 0o644);
}

fn archive_of_tree(root: &Path) -> (Vec<u8>, TreeArchiveIdentity) {
    let mut bytes = Vec::new();
    let identity = write_archive(root, &LIMITS, &mut bytes).unwrap();

    (bytes, identity)
}

fn extract_bytes(bytes: &[u8], destination: &Path) -> Result<ExtractedTree, TreeIdentityError> {
    extract_archive(Cursor::new(bytes.to_vec()), destination, &LIMITS)
}

// ---------------------------------------------------------------------------
// Raw archive construction for hostile inputs.
// ---------------------------------------------------------------------------

fn pad_to_block(bytes: &mut Vec<u8>) {
    let padding = (BLOCK_BYTES - bytes.len() % BLOCK_BYTES) % BLOCK_BYTES;

    bytes.resize(bytes.len() + padding, 0);
}

fn raw_with_link(path: &[u8], typeflag: u8, mode: u32, content: &[u8], link: &[u8]) -> Vec<u8> {
    let block = encode_header(&HeaderSpec {
        path,
        typeflag,
        mode,
        size: content.len() as u64,
        linkname: link,
    })
    .unwrap();
    let mut bytes = block.to_vec();

    bytes.extend_from_slice(content);
    pad_to_block(&mut bytes);

    bytes
}

fn raw(path: &[u8], typeflag: u8, mode: u32, content: &[u8]) -> Vec<u8> {
    raw_with_link(path, typeflag, mode, content, b"")
}

fn file(path: &str, content: &[u8]) -> Vec<u8> {
    raw(path.as_bytes(), b'0', 0o644, content)
}

fn directory(path: &str) -> Vec<u8> {
    raw(format!("{path}/").as_bytes(), b'5', 0o755, b"")
}

fn gnu_long_name(path: &[u8]) -> Vec<u8> {
    let mut content = path.to_vec();

    content.push(0);

    raw(b"././@LongLink", b'L', 0o644, &content)
}

fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body = 1 + key.len() + 1 + value.len() + 1;
    let mut total = body + 1;

    while body + total.to_string().len() != total {
        total = body + total.to_string().len();
    }

    let mut record = format!("{total} {key}=").into_bytes();

    record.extend_from_slice(value);
    record.push(b'\n');

    record
}

fn pax_path(path: &[u8]) -> Vec<u8> {
    raw(b"PaxHeader/entry", b'x', 0o644, &pax_record("path", path))
}

/// A file entry whose real path is carried by a GNU long-name record.
fn gnu_long_file(path: &[u8], content: &[u8]) -> Vec<u8> {
    let mut bytes = gnu_long_name(path);

    bytes.extend(raw(b"placeholder", b'0', 0o644, content));

    bytes
}

/// A file entry whose real path is carried by a PAX `path` record.
fn pax_file(path: &[u8], content: &[u8]) -> Vec<u8> {
    let mut bytes = pax_path(path);

    bytes.extend(raw(b"placeholder", b'0', 0o644, content));

    bytes
}

fn ok_entry() -> Vec<u8> {
    file("ok.txt", b"data")
}

fn terminate(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.extend_from_slice(&[0; 2 * BLOCK_BYTES]);

    bytes
}

/// A well-formed archive of `ok.txt` followed by `parts`.
fn archive_of(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = ok_entry();

    for part in parts {
        bytes.extend_from_slice(part);
    }

    terminate(bytes)
}

struct Case {
    label: &'static str,
    bytes: Vec<u8>,
    limits: TreeLimits,
    matches: fn(&TreeIdentityError) -> bool,
}

fn case(label: &'static str, parts: Vec<Vec<u8>>, matches: fn(&TreeIdentityError) -> bool) -> Case {
    Case {
        label,
        bytes: archive_of(&parts),
        limits: LIMITS,
        matches,
    }
}

fn raw_case(label: &'static str, bytes: Vec<u8>, matches: fn(&TreeIdentityError) -> bool) -> Case {
    Case {
        label,
        bytes,
        limits: LIMITS,
        matches,
    }
}

macro_rules! invalid {
    ($reason:ident) => {
        |error: &TreeIdentityError| {
            matches!(
                error,
                TreeIdentityError::InvalidPath {
                    reason: PathRefusal::$reason,
                    ..
                }
            )
        }
    };
}

macro_rules! unsupported {
    ($kind:pat) => {
        |error: &TreeIdentityError| {
            matches!(
                error,
                TreeIdentityError::UnsupportedEntry { kind: $kind, .. }
            )
        }
    };
}

macro_rules! variant {
    ($pattern:pat) => {
        |error: &TreeIdentityError| matches!(error, $pattern)
    };
}

fn sparse_entry(path: &str) -> Vec<u8> {
    let mut bytes = raw(path.as_bytes(), b'S', 0o644, b"");

    bytes[257..265].copy_from_slice(b"ustar  \0");
    bytes[483..495].copy_from_slice(b"00000000000\0");

    let mut block = [0_u8; BLOCK_BYTES];

    block.copy_from_slice(&bytes[..BLOCK_BYTES]);
    seal_checksum(&mut block);
    bytes[..BLOCK_BYTES].copy_from_slice(&block);

    bytes
}

fn hostile_cases() -> Vec<Case> {
    let mut corrupt = ok_entry();

    corrupt[0] ^= 0x55;

    let truncated_content = {
        let mut bytes = ok_entry();
        let mut header = raw(b"cut.bin", b'0', 0o644, &[7; 100]);

        header.truncate(BLOCK_BYTES + 10);
        bytes.extend(header);

        bytes
    };
    let truncated_padding = {
        let mut bytes = ok_entry();
        let mut entry = raw(b"cut.bin", b'0', 0o644, b"data");

        entry.truncate(BLOCK_BYTES + 4);
        bytes.extend(entry);

        bytes
    };
    let truncated_header = {
        let mut bytes = ok_entry();

        bytes.extend_from_slice(&raw(b"cut.bin", b'0', 0o644, b"")[..100]);

        bytes
    };
    let mut trailing = terminate(ok_entry());

    trailing.extend_from_slice(b"junk");

    let mut cases = vec![
        case(
            "parent directory",
            vec![file("../evil", b"x")],
            invalid!(ParentDirectory),
        ),
        case(
            "nested parent directory",
            vec![file("a/../../evil", b"x")],
            invalid!(ParentDirectory),
        ),
        case(
            "current directory prefix",
            vec![file("./file", b"x")],
            invalid!(CurrentDirectory),
        ),
        case(
            "current directory inside",
            vec![file("a/./b", b"x")],
            invalid!(CurrentDirectory),
        ),
        case(
            "absolute path",
            vec![file("/etc/evil", b"x")],
            invalid!(Absolute),
        ),
        case(
            "empty component",
            vec![file("a//b", b"x")],
            invalid!(EmptyComponent),
        ),
        case(
            "file with trailing slash",
            vec![file("name/", b"x")],
            invalid!(EmptyComponent),
        ),
        case(
            "NUL in a long name",
            vec![gnu_long_file(b"a\0b", b"x")],
            invalid!(Nul),
        ),
        case(
            "backslash",
            vec![raw(b"a\\b", b'0', 0o644, b"x")],
            invalid!(Backslash),
        ),
        case(
            "non-UTF-8 name",
            vec![raw(&[0xff, b'a'], b'0', 0o644, b"x")],
            invalid!(NonUtf8),
        ),
        case(
            "non-ASCII name",
            vec![raw("caf\u{e9}".as_bytes(), b'0', 0o644, b"x")],
            invalid!(NonAscii),
        ),
        case(
            "GNU long name resolves to a traversal",
            vec![gnu_long_file(b"../../evil", b"x")],
            invalid!(ParentDirectory),
        ),
        case(
            "PAX path resolves to a traversal",
            vec![pax_file(b"../evil", b"x")],
            invalid!(ParentDirectory),
        ),
        case(
            "PAX path resolves to an absolute path",
            vec![pax_file(b"/abs/evil", b"x")],
            invalid!(Absolute),
        ),
        case(
            "symlink entry",
            vec![raw_with_link(b"link", b'2', 0o777, b"", b"/etc/passwd")],
            unsupported!(UnsupportedKind::Symlink),
        ),
        case(
            "hardlink entry",
            vec![raw_with_link(b"link", b'1', 0o644, b"", b"ok.txt")],
            unsupported!(UnsupportedKind::HardLink),
        ),
        case(
            "character device entry",
            vec![raw(b"dev", b'3', 0o644, b"")],
            unsupported!(UnsupportedKind::CharacterDevice),
        ),
        case(
            "block device entry",
            vec![raw(b"dev", b'4', 0o644, b"")],
            unsupported!(UnsupportedKind::BlockDevice),
        ),
        case(
            "fifo entry",
            vec![raw(b"pipe", b'6', 0o644, b"")],
            unsupported!(UnsupportedKind::Fifo),
        ),
        case(
            "contiguous entry",
            vec![raw(b"cont", b'7', 0o644, b"x")],
            unsupported!(UnsupportedKind::Contiguous),
        ),
        case(
            "sparse entry",
            vec![sparse_entry("sparse")],
            unsupported!(UnsupportedKind::Sparse),
        ),
        case(
            "global PAX header",
            vec![raw(
                b"pax_global",
                b'g',
                0o644,
                &pax_record("comment", b"x"),
            )],
            unsupported!(UnsupportedKind::Other(b'g')),
        ),
        case(
            "duplicate conflicting file",
            vec![file("dup", b"one"), file("dup", b"two")],
            variant!(TreeIdentityError::DuplicateEntry { .. }),
        ),
        case(
            "file then directory of the same name",
            vec![file("x", b"one"), directory("x")],
            variant!(TreeIdentityError::DuplicateEntry { .. }),
        ),
        case(
            "case-fold collision",
            vec![file("Readme", b"one"), file("README", b"two")],
            variant!(TreeIdentityError::CaseCollision { .. }),
        ),
        case(
            "case-fold collision in a parent",
            vec![directory("Dir"), file("dir/x", b"one")],
            variant!(TreeIdentityError::CaseCollision { .. }),
        ),
        case(
            "missing parent",
            vec![file("a/b", b"x")],
            variant!(TreeIdentityError::MissingParent { .. }),
        ),
        case(
            "parent is a file",
            vec![file("a", b"x"), file("a/b", b"x")],
            variant!(TreeIdentityError::MissingParent { .. }),
        ),
        case(
            "directory with content",
            vec![raw(b"dir/", b'5', 0o755, b"content")],
            variant!(TreeIdentityError::DirectoryWithContent { .. }),
        ),
        raw_case(
            "truncated content",
            truncated_content,
            variant!(TreeIdentityError::TruncatedEntry { .. }),
        ),
        raw_case(
            "truncated padding",
            truncated_padding,
            variant!(TreeIdentityError::ArchiveRead(_)),
        ),
        raw_case(
            "truncated header",
            truncated_header,
            variant!(TreeIdentityError::ArchiveRead(_)),
        ),
        raw_case(
            "no end-of-archive marker",
            ok_entry(),
            variant!(TreeIdentityError::MissingTerminator),
        ),
        raw_case(
            "one end-of-archive block",
            {
                let mut bytes = ok_entry();

                bytes.extend_from_slice(&[0; BLOCK_BYTES]);

                bytes
            },
            variant!(TreeIdentityError::MissingTerminator),
        ),
        raw_case(
            "data after the end-of-archive marker",
            trailing,
            variant!(TreeIdentityError::TrailingData),
        ),
        raw_case(
            "bad header checksum",
            terminate(corrupt),
            variant!(TreeIdentityError::ArchiveRead(_)),
        ),
    ];

    cases.push(Case {
        limits: TreeLimits {
            max_file_bytes: 8,
            ..LIMITS
        },
        ..case(
            "oversized file",
            vec![file("big", &[1; 9])],
            variant!(TreeIdentityError::LimitExceeded {
                limit: TreeLimit::FileBytes,
                ..
            }),
        )
    });
    cases.push(Case {
        limits: TreeLimits {
            max_total_bytes: 8,
            ..LIMITS
        },
        ..case(
            "total size over the limit",
            vec![file("second", &[1; 5])],
            variant!(TreeIdentityError::LimitExceeded {
                limit: TreeLimit::TotalBytes,
                ..
            }),
        )
    });
    cases.push(Case {
        limits: TreeLimits {
            max_depth: 2,
            ..LIMITS
        },
        ..case(
            "over depth",
            vec![directory("a"), directory("a/b"), file("a/b/c", b"x")],
            variant!(TreeIdentityError::LimitExceeded {
                limit: TreeLimit::Depth,
                ..
            }),
        )
    });
    cases.push(Case {
        limits: TreeLimits {
            max_entries: 2,
            ..LIMITS
        },
        ..case(
            "over entry count",
            vec![file("x", b"1"), file("y", b"2")],
            variant!(TreeIdentityError::LimitExceeded {
                limit: TreeLimit::Entries,
                ..
            }),
        )
    });

    cases
}

// ---------------------------------------------------------------------------
// Canonical digest and archive bytes.
// ---------------------------------------------------------------------------

#[test]
fn golden_tree_digest_and_archive_match_the_independent_vectors() {
    let root = TestDirectory::new("golden");

    build_golden(root.path());

    let (bytes, identity) = archive_of_tree(root.path());

    assert_eq!(identity.tree_sha256, GOLDEN_TREE_SHA256);
    assert_eq!(identity.tar_sha256, GOLDEN_TAR_SHA256);
    assert_eq!(identity.entries, 6);
    assert_eq!(bytes.len(), GOLDEN_TAR_BYTES);
    assert_eq!(
        tree_sha256(root.path(), &LIMITS).unwrap(),
        GOLDEN_TREE_SHA256
    );
}

#[test]
fn long_path_tree_uses_the_ustar_prefix_field_and_matches_the_vectors() {
    let root = TestDirectory::new("long-golden");

    build_long(root.path(), 3);

    let (bytes, identity) = archive_of_tree(root.path());

    assert_eq!(identity.tree_sha256, LONG_TREE_SHA256);
    assert_eq!(identity.tar_sha256, LONG_TAR_SHA256);
    assert_eq!(bytes.len(), LONG_TAR_BYTES);
}

#[test]
fn paths_beyond_the_ustar_fields_are_unarchivable_but_still_have_a_digest() {
    let root = TestDirectory::new("too-long");

    build_long(root.path(), 4);

    let error = write_archive(root.path(), &LIMITS, io::sink()).unwrap_err();

    assert!(
        matches!(
            error,
            TreeIdentityError::Unarchivable {
                reason: UnarchivableReason::PathTooLong,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(tree_sha256(root.path(), &LIMITS).unwrap().len(), 64);
}

#[test]
fn consecutive_archive_builds_are_byte_identical() {
    let root = TestDirectory::new("repeat");

    build_golden(root.path());

    let (first, first_identity) = archive_of_tree(root.path());
    let (second, second_identity) = archive_of_tree(root.path());

    assert_eq!(first, second);
    assert_eq!(first_identity, second_identity);
}

#[test]
fn archive_headers_are_normalized_and_directories_are_explicit() {
    let root = TestDirectory::new("headers");

    write_file(root.path(), "plain.txt", b"plain", 0o600);
    write_file(root.path(), "tool.sh", b"#!/bin/sh\n", 0o700);
    fs::create_dir(root.join("dir")).unwrap();
    set_mode(&root.join("dir"), 0o700);

    let (bytes, _) = archive_of_tree(root.path());
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let mut seen = Vec::new();

    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let header = entry.header();

        assert_eq!(header.mtime().unwrap(), 0);
        assert_eq!(header.uid().unwrap(), 0);
        assert_eq!(header.gid().unwrap(), 0);
        assert!(header.as_ustar().is_some());
        seen.push((
            String::from_utf8(entry.path_bytes().into_owned()).unwrap(),
            header.entry_type().as_byte(),
            header.mode().unwrap(),
        ));
    }

    assert_eq!(
        seen,
        vec![
            ("dir/".to_owned(), b'5', 0o755),
            ("plain.txt".to_owned(), b'0', 0o644),
            ("tool.sh".to_owned(), b'0', 0o755),
        ]
    );
}

#[test]
fn entries_sort_by_path_bytes_with_parents_first() {
    let root = TestDirectory::new("order");

    write_file(root.path(), "a/b", b"1", 0o644);
    write_file(root.path(), "a-b", b"2", 0o644);
    write_file(root.path(), "a.b", b"3", 0o644);

    let directory = open_directory(root.path()).unwrap();
    let paths: Vec<String> = scan_tree(&directory, &LIMITS)
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();

    assert_eq!(paths, ["a", "a-b", "a.b", "a/b"]);
}

#[test]
fn creation_order_does_not_change_digest_or_archive() {
    let forward = TestDirectory::new("forward");
    let reverse = TestDirectory::new("reverse");

    write_file(forward.path(), "one/a.txt", b"a", 0o644);
    write_file(forward.path(), "one/b.txt", b"b", 0o755);
    write_file(forward.path(), "two/c.txt", b"c", 0o644);
    fs::create_dir(forward.join("three")).unwrap();

    fs::create_dir(reverse.join("three")).unwrap();
    write_file(reverse.path(), "two/c.txt", b"c", 0o644);
    write_file(reverse.path(), "one/b.txt", b"b", 0o755);
    write_file(reverse.path(), "one/a.txt", b"a", 0o644);

    assert_eq!(
        archive_of_tree(forward.path()),
        archive_of_tree(reverse.path())
    );
}

#[test]
fn an_empty_directory_is_an_entry_that_changes_the_digest() {
    let without = TestDirectory::new("without-empty");
    let with = TestDirectory::new("with-empty");

    write_file(without.path(), "file", b"x", 0o644);
    write_file(with.path(), "file", b"x", 0o644);
    fs::create_dir(with.join("empty")).unwrap();

    assert_ne!(
        tree_sha256(without.path(), &LIMITS).unwrap(),
        tree_sha256(with.path(), &LIMITS).unwrap()
    );
}

#[test]
fn path_and_content_are_framed_so_boundaries_cannot_shift() {
    let split_early = TestDirectory::new("frame-early");
    let split_late = TestDirectory::new("frame-late");

    write_file(split_early.path(), "ab", b"c", 0o644);
    write_file(split_late.path(), "a", b"bc", 0o644);

    assert_ne!(
        tree_sha256(split_early.path(), &LIMITS).unwrap(),
        tree_sha256(split_late.path(), &LIMITS).unwrap()
    );
}

#[test]
fn content_changes_the_digest() {
    let root = TestDirectory::new("content");

    write_file(root.path(), "file", b"one", 0o644);

    let before = tree_sha256(root.path(), &LIMITS).unwrap();

    write_file(root.path(), "file", b"two", 0o644);

    assert_ne!(before, tree_sha256(root.path(), &LIMITS).unwrap());
}

#[test]
fn the_executable_bit_changes_the_digest_and_the_archive_mode() {
    let root = TestDirectory::new("exec");

    write_file(root.path(), "f", b"body", 0o644);

    let (plain_bytes, plain) = archive_of_tree(root.path());

    set_mode(&root.join("f"), 0o755);

    let (exec_bytes, exec) = archive_of_tree(root.path());

    assert_ne!(plain.tree_sha256, exec.tree_sha256);
    assert_ne!(plain.tar_sha256, exec.tar_sha256);
    assert_eq!(&plain_bytes[100..107], b"0000644");
    assert_eq!(&exec_bytes[100..107], b"0000755");
}

#[test]
fn any_execute_bit_counts_as_executable() {
    let root = TestDirectory::new("exec-any");

    write_file(root.path(), "f", b"body", 0o755);

    let executable = tree_sha256(root.path(), &LIMITS).unwrap();

    for mode in [0o700, 0o555, 0o500, 0o711, 0o541] {
        set_mode(&root.join("f"), mode);

        assert_eq!(
            tree_sha256(root.path(), &LIMITS).unwrap(),
            executable,
            "mode {mode:o}"
        );
    }
}

#[test]
fn non_executable_mode_differences_do_not_change_the_digest() {
    let root = TestDirectory::new("mode");

    write_file(root.path(), "f", b"body", 0o644);

    let baseline = archive_of_tree(root.path());

    for mode in [0o600, 0o640, 0o666, 0o444, 0o400, 0o604] {
        set_mode(&root.join("f"), mode);

        assert!(archive_of_tree(root.path()) == baseline, "mode {mode:o}");
    }
}

#[test]
fn freezing_a_tree_read_only_does_not_change_its_identity() {
    let root = TestDirectory::new("frozen");

    build_golden(root.path());
    make_tree_read_only(root.path()).unwrap();

    let (_, identity) = archive_of_tree(root.path());

    assert_eq!(identity.tree_sha256, GOLDEN_TREE_SHA256);
    assert_eq!(identity.tar_sha256, GOLDEN_TAR_SHA256);
}

#[test]
fn directory_modes_do_not_change_the_digest() {
    let root = TestDirectory::new("dir-mode");

    build_golden(root.path());
    set_mode(&root.join("docs"), 0o700);
    set_mode(&root.join("empty"), 0o555);

    assert_eq!(
        tree_sha256(root.path(), &LIMITS).unwrap(),
        GOLDEN_TREE_SHA256
    );
}

#[test]
fn a_file_changed_after_the_scan_is_refused() {
    let root = TestDirectory::new("changed");

    write_file(root.path(), "f", b"abc", 0o644);

    let directory = open_directory(root.path()).unwrap();
    let entries = scan_tree(&directory, &LIMITS).unwrap();

    write_file(root.path(), "f", b"abcdef", 0o644);

    let grown = write_entries(&directory, &entries, io::sink()).unwrap_err();

    assert!(
        matches!(grown, TreeIdentityError::ChangedDuringRead { .. }),
        "{grown:?}"
    );

    write_file(root.path(), "f", b"abc", 0o755);

    let flipped = write_entries(&directory, &entries, io::sink()).unwrap_err();

    assert!(
        matches!(flipped, TreeIdentityError::ChangedDuringRead { .. }),
        "{flipped:?}"
    );
}

// ---------------------------------------------------------------------------
// Scan refusals.
// ---------------------------------------------------------------------------

fn scan_error(root: &Path) -> TreeIdentityError {
    tree_sha256(root, &LIMITS).unwrap_err()
}

#[test]
fn scan_refuses_symlinks() {
    for (label, target) in [
        ("file", "target.txt"),
        ("directory", "target-dir"),
        ("dangling", "missing"),
    ] {
        let root = TestDirectory::new(&format!("symlink-{label}"));

        write_file(root.path(), "target.txt", b"x", 0o644);
        fs::create_dir(root.join("target-dir")).unwrap();
        symlink(target, root.join("link")).unwrap();

        assert!(
            matches!(
                scan_error(root.path()),
                TreeIdentityError::UnsupportedEntry {
                    kind: UnsupportedKind::Symlink,
                    ..
                }
            ),
            "{label}"
        );
    }
}

#[test]
fn scan_refuses_a_symlinked_root_and_a_file_root() {
    let root = TestDirectory::new("root");

    write_file(root.path(), "real/file", b"x", 0o644);
    symlink(root.join("real"), root.join("alias")).unwrap();

    assert!(matches!(
        scan_error(&root.join("alias")),
        TreeIdentityError::UnsafeRoot { .. }
    ));
    assert!(matches!(
        scan_error(&root.join("real/file")),
        TreeIdentityError::UnsafeRoot { .. }
    ));
}

#[test]
fn scan_refuses_hardlinked_files() {
    let root = TestDirectory::new("hardlink");

    write_file(root.path(), "one", b"x", 0o644);
    fs::hard_link(root.join("one"), root.join("two")).unwrap();

    assert!(matches!(
        scan_error(root.path()),
        TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::HardLink,
            ..
        }
    ));
}

#[test]
fn scan_refuses_fifos_and_sockets() {
    let fifo = TestDirectory::new("fifo");

    assert!(
        Command::new("mkfifo")
            .arg(fifo.join("pipe"))
            .status()
            .unwrap()
            .success()
    );
    assert!(matches!(
        scan_error(fifo.path()),
        TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::Fifo,
            ..
        }
    ));

    let socket = TestDirectory::new("sock");
    let _listener = UnixListener::bind(socket.join("s")).unwrap();

    assert!(matches!(
        scan_error(socket.path()),
        TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::Socket,
            ..
        }
    ));
}

#[test]
fn device_files_are_classified_as_devices() {
    let dev = Dir::open_ambient_dir("/dev", ambient_authority()).unwrap();
    let null = dev.symlink_metadata("null").unwrap();

    assert_eq!(
        unsupported_kind(&null.file_type()),
        UnsupportedKind::CharacterDevice
    );
}

#[test]
fn component_validation_names_each_refusal() {
    let refused: [(&[u8], PathRefusal); 7] = [
        (b"", PathRefusal::EmptyComponent),
        (b".", PathRefusal::CurrentDirectory),
        (b"..", PathRefusal::ParentDirectory),
        (b"a\0b", PathRefusal::Nul),
        (b"a\\b", PathRefusal::Backslash),
        (&[0xff, b'a'], PathRefusal::NonUtf8),
        ("caf\u{e9}".as_bytes(), PathRefusal::NonAscii),
    ];

    for (component, reason) in refused {
        assert_eq!(
            validate_component(component).unwrap_err(),
            reason,
            "{component:?}"
        );
    }

    for accepted in ["file.php", ".hidden", "a b", "...", "UPPER"] {
        assert_eq!(validate_component(accepted.as_bytes()).unwrap(), accepted);
    }
}

#[test]
fn archive_paths_are_normalized_or_refused() {
    assert_eq!(parse_archive_path(b"dir/", true).unwrap(), "dir");
    assert_eq!(parse_archive_path(b"a/b/c", false).unwrap(), "a/b/c");

    for (bytes, directory, reason) in [
        (&b""[..], false, PathRefusal::Empty),
        (b"/x", false, PathRefusal::Absolute),
        (b"dir/", false, PathRefusal::EmptyComponent),
        (b"a//", true, PathRefusal::EmptyComponent),
        (b"a/../b", false, PathRefusal::ParentDirectory),
    ] {
        let error = parse_archive_path(bytes, directory).unwrap_err();

        assert!(
            matches!(&error, TreeIdentityError::InvalidPath { reason: found, .. } if *found == reason),
            "{bytes:?}: {error:?}"
        );
    }
}

#[test]
fn scan_refuses_non_ascii_names() {
    let root = TestDirectory::new("non-ascii");

    File::create(root.join("caf\u{e9}.txt")).unwrap();

    assert!(matches!(
        scan_error(root.path()),
        TreeIdentityError::InvalidPath {
            reason: PathRefusal::NonAscii,
            ..
        }
    ));
}

#[test]
fn scan_refuses_non_utf8_names_where_the_filesystem_allows_them() {
    let root = TestDirectory::new("non-utf8");
    let name = OsStr::from_bytes(&[0xff, b'x']);

    // APFS rejects non-UTF-8 names at creation; the component validator test
    // covers that platform.
    if File::create(root.path().join(name)).is_err() {
        return;
    }

    assert!(matches!(
        scan_error(root.path()),
        TreeIdentityError::InvalidPath {
            reason: PathRefusal::NonUtf8,
            ..
        }
    ));
}

#[test]
fn registry_refuses_case_folded_duplicates_and_orphans() {
    let file = |path: &str| TreeEntry {
        path: path.to_owned(),
        kind: EntryKind::File {
            executable: false,
            size: 0,
        },
    };
    let directory = |path: &str| TreeEntry {
        path: path.to_owned(),
        kind: EntryKind::Directory,
    };
    let mut registry = PathRegistry::new();

    registry.register(file("a.txt")).unwrap();
    registry.register(directory("Dir")).unwrap();

    assert!(matches!(
        registry.register(file("A.txt")),
        Err(TreeIdentityError::CaseCollision { .. })
    ));
    assert!(matches!(
        registry.register(file("a.txt")),
        Err(TreeIdentityError::DuplicateEntry { .. })
    ));
    assert!(matches!(
        registry.register(file("dir/x")),
        Err(TreeIdentityError::CaseCollision { .. })
    ));
    assert!(matches!(
        registry.register(file("missing/x")),
        Err(TreeIdentityError::MissingParent { .. })
    ));
    assert!(matches!(
        registry.register(file("a.txt/x")),
        Err(TreeIdentityError::MissingParent { .. })
    ));

    registry.register(file("Dir/x")).unwrap();
}

#[test]
fn scan_refuses_case_collisions_on_case_sensitive_filesystems() {
    let root = TestDirectory::new("case");

    File::create(root.join("a")).unwrap();

    if root.join("A").exists() {
        return;
    }

    File::create(root.join("A")).unwrap();

    assert!(matches!(
        scan_error(root.path()),
        TreeIdentityError::CaseCollision { .. }
    ));
}

#[test]
fn scan_enforces_every_limit() {
    let root = TestDirectory::new("limits");

    write_file(root.path(), "a/b/c.txt", b"12345", 0o644);
    write_file(root.path(), "d.txt", b"123456", 0o644);

    let expect = |limits: TreeLimits, wanted: TreeLimit| {
        let error = tree_sha256(root.path(), &limits).unwrap_err();

        assert!(
            matches!(&error, TreeIdentityError::LimitExceeded { limit, .. } if *limit == wanted),
            "{wanted:?}: {error:?}"
        );
    };

    expect(
        TreeLimits {
            max_entries: 3,
            ..LIMITS
        },
        TreeLimit::Entries,
    );
    expect(
        TreeLimits {
            max_depth: 2,
            ..LIMITS
        },
        TreeLimit::Depth,
    );
    expect(
        TreeLimits {
            max_file_bytes: 5,
            ..LIMITS
        },
        TreeLimit::FileBytes,
    );
    expect(
        TreeLimits {
            max_total_bytes: 10,
            ..LIMITS
        },
        TreeLimit::TotalBytes,
    );

    tree_sha256(
        root.path(),
        &TreeLimits {
            max_entries: 5,
            max_depth: 3,
            max_file_bytes: 6,
            max_total_bytes: 11,
        },
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Extraction.
// ---------------------------------------------------------------------------

#[test]
fn extraction_reproduces_the_tree_and_normalizes_modes() {
    let source = TestDirectory::new("source");
    let destination = TestDirectory::new("destination");

    write_file(source.path(), "top.txt", b"top", 0o600);
    write_file(source.path(), "docs/readme.txt", b"hello\n", 0o444);
    write_file(source.path(), "bin/run", b"#!/bin/sh\nexit 0\n", 0o700);
    fs::create_dir(source.join("empty")).unwrap();
    make_tree_read_only(source.path()).unwrap();

    let (bytes, identity) = archive_of_tree(source.path());
    let extracted = extract_bytes(&bytes, destination.path()).unwrap();

    assert_eq!(extracted.tree_sha256, identity.tree_sha256);
    assert_eq!(extracted.entries, identity.entries);
    assert_eq!(mode_of(&destination.join("top.txt")), 0o644);
    assert_eq!(mode_of(&destination.join("docs/readme.txt")), 0o644);
    assert_eq!(mode_of(&destination.join("bin/run")), 0o755);
    assert_eq!(mode_of(&destination.join("docs")), 0o755);
    assert_eq!(mode_of(&destination.join("empty")), 0o755);
    assert_eq!(fs::read(destination.join("top.txt")).unwrap(), b"top");
}

#[test]
fn extracting_the_golden_archive_yields_the_golden_digest() {
    let source = TestDirectory::new("golden-source");
    let destination = TestDirectory::new("golden-destination");

    build_golden(source.path());

    let (bytes, _) = archive_of_tree(source.path());
    let extracted = extract_bytes(&bytes, destination.path()).unwrap();

    assert_eq!(extracted.tree_sha256, GOLDEN_TREE_SHA256);
    assert_eq!(extracted.entries, 6);
    extracted.require_tree_sha256(GOLDEN_TREE_SHA256).unwrap();
}

#[test]
fn extraction_resolves_long_names_before_validating_them() {
    let deep = |levels: usize| -> Vec<String> {
        (0..levels)
            .map(|level| long_component((b'a' + level as u8) as char))
            .collect()
    };
    let components = deep(4);

    for (label, encode) in [
        ("gnu", gnu_long_file as fn(&[u8], &[u8]) -> Vec<u8>),
        ("pax", pax_file as fn(&[u8], &[u8]) -> Vec<u8>),
    ] {
        let destination = TestDirectory::new(&format!("long-{label}"));
        let expected = TestDirectory::new(&format!("long-{label}-expected"));
        let mut parts = Vec::new();
        let mut prefix = String::new();

        for component in &components[..3] {
            prefix.push_str(component);
            parts.push(long_directory(label, &prefix));
            prefix.push('/');
        }

        let leaf = format!("{prefix}{}", components[3]);

        parts.push(encode(leaf.as_bytes(), b"long\n"));

        build_long(expected.path(), 4);

        let extracted = extract_archive(
            Cursor::new(terminate(parts.concat())),
            destination.path(),
            &LIMITS,
        )
        .unwrap_or_else(|error| panic!("{label}: {error:?}"));

        assert_eq!(
            extracted.tree_sha256,
            tree_sha256(expected.path(), &LIMITS).unwrap(),
            "{label}"
        );
    }
}

fn long_directory(style: &str, path: &str) -> Vec<u8> {
    let full = format!("{path}/");
    let mut bytes = if style == "gnu" {
        gnu_long_name(full.as_bytes())
    } else {
        pax_path(full.as_bytes())
    };

    bytes.extend(raw(b"placeholder/", b'5', 0o755, b""));

    bytes
}

#[test]
fn hostile_corpus_is_refused_without_touching_anything_outside() {
    for case in hostile_cases() {
        let scratch = TestDirectory::new("hostile");
        let destination = scratch.join("dest");
        let witness = scratch.join("witness");

        fs::create_dir(&destination).unwrap();
        fs::create_dir(&witness).unwrap();
        fs::write(witness.join("sentinel"), b"untouched").unwrap();

        let error = extract_archive(Cursor::new(case.bytes), &destination, &case.limits)
            .expect_err(case.label);

        assert!((case.matches)(&error), "{}: {error:?}", case.label);
        assert!(
            names(&destination).is_empty(),
            "{}: destination not clean: {:?}",
            case.label,
            names(&destination)
        );
        assert_eq!(
            names(scratch.path()),
            BTreeSet::from(["dest".to_owned(), "witness".to_owned()]),
            "{}",
            case.label
        );
        assert_eq!(
            names(&witness),
            BTreeSet::from(["sentinel".to_owned()]),
            "{}",
            case.label
        );
        assert_eq!(
            fs::read(witness.join("sentinel")).unwrap(),
            b"untouched",
            "{}",
            case.label
        );
    }
}

#[test]
fn a_traversal_entry_never_creates_its_target() {
    let scratch = TestDirectory::new("traversal");
    let destination = scratch.join("dest");

    fs::create_dir(&destination).unwrap();

    let bytes = archive_of(&[file("../escaped.txt", b"x"), file("ignored", b"x")]);

    extract_archive(Cursor::new(bytes), &destination, &LIMITS).unwrap_err();

    assert!(!scratch.join("escaped.txt").exists());
}

#[test]
fn a_failed_extraction_removes_directories_it_created() {
    let destination = TestDirectory::new("partial");
    let bytes = archive_of(&[
        directory("kept-until-failure"),
        file("kept-until-failure/inner", b"x"),
        file("../evil", b"x"),
    ]);

    extract_archive(Cursor::new(bytes), destination.path(), &LIMITS).unwrap_err();

    assert!(names(destination.path()).is_empty());
}

#[test]
fn extraction_refuses_a_non_empty_destination_and_leaves_it_alone() {
    let destination = TestDirectory::new("occupied");

    write_file(destination.path(), "existing.txt", b"mine", 0o644);

    let error = extract_bytes(&archive_of(&[]), destination.path()).unwrap_err();

    assert!(matches!(
        error,
        TreeIdentityError::DestinationNotEmpty { .. }
    ));
    assert_eq!(fs::read(destination.join("existing.txt")).unwrap(), b"mine");
}

#[test]
fn extraction_refuses_a_symlinked_destination() {
    let scratch = TestDirectory::new("symlink-destination");

    fs::create_dir(scratch.join("real")).unwrap();
    symlink(scratch.join("real"), scratch.join("alias")).unwrap();

    let error = extract_bytes(&archive_of(&[]), &scratch.join("alias")).unwrap_err();

    assert!(matches!(error, TreeIdentityError::UnsafeRoot { .. }));
    assert!(names(&scratch.join("real")).is_empty());
}

#[test]
fn digest_mismatch_is_typed_and_removes_the_output() {
    let source = TestDirectory::new("mismatch-source");
    let destination = TestDirectory::new("mismatch-destination");

    build_golden(source.path());

    let (bytes, _) = archive_of_tree(source.path());
    let wrong = "0".repeat(64);
    let error = extract_archive_expecting(
        Cursor::new(bytes.clone()),
        destination.path(),
        &LIMITS,
        &wrong,
    )
    .unwrap_err();

    match error {
        TreeIdentityError::DigestMismatch { expected, actual } => {
            assert_eq!(expected, wrong);
            assert_eq!(actual, GOLDEN_TREE_SHA256);
        }
        other => panic!("{other:?}"),
    }
    assert!(names(destination.path()).is_empty());

    let extracted = extract_archive_expecting(
        Cursor::new(bytes),
        destination.path(),
        &LIMITS,
        GOLDEN_TREE_SHA256,
    )
    .unwrap();

    assert_eq!(extracted.entries, 6);
    assert!(destination.join("bin/run").exists());
}

#[test]
fn the_digest_helper_reports_both_values() {
    let tree = ExtractedTree {
        tree_sha256: "a".repeat(64),
        entries: 1,
        files: 1,
    };

    tree.require_tree_sha256(&"a".repeat(64)).unwrap();

    assert!(matches!(
        tree.require_tree_sha256(&"b".repeat(64)),
        Err(TreeIdentityError::DigestMismatch { .. })
    ));
}

struct FailingReader {
    inner: Cursor<Vec<u8>>,
    remaining: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::other("stream interrupted"));
        }

        let limit = buffer.len().min(self.remaining);
        let read = self.inner.read(&mut buffer[..limit])?;

        self.remaining -= read;

        Ok(read)
    }
}

/// A header for a record of `size` bytes, followed by that many bytes that are
/// never held in memory here.
fn giant_record(typeflag: u8, size: u64) -> impl Read {
    let header = encode_header(&HeaderSpec {
        path: b"././@LongLink",
        typeflag,
        mode: 0o644,
        size,
        linkname: b"",
    })
    .unwrap();

    Cursor::new(header.to_vec()).chain(io::repeat(b'a').take(size))
}

const SMALL_LIMITS: TreeLimits = TreeLimits {
    max_entries: 4,
    max_depth: 8,
    max_file_bytes: 1024,
    max_total_bytes: 1024,
};

#[test]
fn a_giant_long_name_or_extended_header_record_is_capped_before_it_is_buffered() {
    for (label, typeflag) in [("gnu long name", b'L'), ("pax extended header", b'x')] {
        let destination = TestDirectory::new("giant-record");
        let error = extract_archive(
            giant_record(typeflag, 256 << 20),
            destination.path(),
            &SMALL_LIMITS,
        )
        .unwrap_err();

        assert!(
            matches!(
                error,
                TreeIdentityError::LimitExceeded {
                    limit: TreeLimit::ArchiveBytes,
                    ..
                }
            ),
            "{label}: {error:?}"
        );
        assert!(names(destination.path()).is_empty(), "{label}");

        let error =
            read_leading_member(giant_record(typeflag, 256 << 20), &LEADING_SPEC).unwrap_err();

        assert!(
            matches!(
                error,
                TreeIdentityError::LimitExceeded {
                    limit: TreeLimit::ArchiveBytes,
                    ..
                }
            ),
            "{label} leading: {error:?}"
        );
    }
}

#[test]
fn an_archive_within_its_byte_cap_is_not_refused_for_size() {
    let destination = TestDirectory::new("within-cap");
    let mut bytes = gnu_long_file("a".repeat(200).as_bytes(), b"data");

    bytes.extend(ok_entry());

    let bytes = terminate(bytes);
    let tree = extract_archive(Cursor::new(bytes), destination.path(), &SMALL_LIMITS).unwrap();

    assert_eq!(tree.files, 2);
}

#[test]
fn an_interrupted_stream_leaves_a_clean_destination() {
    let source = TestDirectory::new("interrupted-source");
    let destination = TestDirectory::new("interrupted-destination");

    build_golden(source.path());

    let (bytes, _) = archive_of_tree(source.path());
    let reader = FailingReader {
        inner: Cursor::new(bytes),
        remaining: 2_000,
    };
    let error = extract_archive(reader, destination.path(), &LIMITS).unwrap_err();

    assert!(
        matches!(error, TreeIdentityError::ArchiveRead(_)),
        "{error:?}"
    );
    assert!(names(destination.path()).is_empty());
}

#[test]
fn archive_writing_enforces_limits() {
    let root = TestDirectory::new("write-limits");

    build_golden(root.path());

    let error = write_archive(
        root.path(),
        &TreeLimits {
            max_entries: 2,
            ..LIMITS
        },
        io::sink(),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        TreeIdentityError::LimitExceeded {
            limit: TreeLimit::Entries,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Publication by no-replace rename.
// ---------------------------------------------------------------------------

#[test]
fn concurrent_publishers_leave_one_winner_and_the_losers_reuse_it() {
    const PUBLISHERS: usize = 6;

    let source = TestDirectory::new("race-source");
    let root = TestDirectory::new("race");

    build_golden(source.path());

    let (bytes, identity) = archive_of_tree(source.path());
    let bytes = Arc::new(bytes);
    let published = root.join("published");
    let barrier = Barrier::new(PUBLISHERS);
    let winners = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..PUBLISHERS)
            .map(|index| {
                let bytes = Arc::clone(&bytes);
                let stage = root.join(&format!("stage-{index}"));
                let published = &published;
                let barrier = &barrier;

                scope.spawn(move || {
                    fs::create_dir(&stage).unwrap();
                    extract_archive(Cursor::new(bytes.as_slice()), &stage, &LIMITS).unwrap();
                    barrier.wait();

                    match rename_directory_noreplace(&stage, published) {
                        Ok(()) => true,
                        Err(error) => {
                            assert!(
                                matches!(
                                    error.kind(),
                                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                                ),
                                "{error:?}"
                            );
                            fs::remove_dir_all(&stage).unwrap();

                            false
                        }
                    }
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|won| *won)
            .count()
    });

    assert_eq!(winners, 1);
    assert_eq!(
        tree_sha256(&published, &LIMITS).unwrap(),
        identity.tree_sha256
    );
    assert_eq!(names(root.path()), BTreeSet::from(["published".to_owned()]));
}

// ---------------------------------------------------------------------------
// Leading member.
// ---------------------------------------------------------------------------

const LEADING_NAME: &str = "leading.json";

fn leading_archive(root: &Path, content: &[u8]) -> (Vec<u8>, TreeArchiveIdentity) {
    let tree = ScannedTree::open(root, &[], &LIMITS).unwrap();
    let mut bytes = Vec::new();
    let identity = tree
        .write_archive(
            &LeadingMember {
                name: LEADING_NAME,
                bytes: content,
            },
            &mut bytes,
        )
        .unwrap();

    (bytes, identity)
}

const LEADING_SPEC: LeadingSpec<'static> = LeadingSpec {
    name: LEADING_NAME,
    max_bytes: 1024,
};

#[test]
fn a_leading_member_is_outside_the_tree_digest_and_the_extracted_tree() {
    let source = TestDirectory::new("leading-source");
    let destination = TestDirectory::new("leading-destination");

    build_golden(source.path());

    let (bytes, identity) = leading_archive(source.path(), b"{\"note\":1}");
    let (leading, tree) = extract_archive_with_leading(
        Cursor::new(bytes.clone()),
        destination.path(),
        &LIMITS,
        &LEADING_SPEC,
    )
    .unwrap();

    assert_eq!(leading, b"{\"note\":1}");
    assert_eq!(identity.tree_sha256, GOLDEN_TREE_SHA256);
    assert_eq!(tree.tree_sha256, GOLDEN_TREE_SHA256);
    assert_eq!(tree.entries, 6);
    assert_eq!(tree.files, 3);
    assert_eq!(identity.files, 3);
    assert!(!destination.join(LEADING_NAME).exists());
    assert_ne!(identity.tar_sha256, GOLDEN_TAR_SHA256);
    assert_eq!(
        read_leading_member(Cursor::new(bytes), &LEADING_SPEC).unwrap(),
        b"{\"note\":1}"
    );
}

#[test]
fn a_tree_with_an_entry_at_the_leading_path_is_refused() {
    let source = TestDirectory::new("leading-reserved");

    build_golden(source.path());
    write_file(source.path(), "LEADING.json", b"{}", 0o644);

    let tree = ScannedTree::open(source.path(), &[], &LIMITS).unwrap();
    let error = tree
        .write_archive(
            &LeadingMember {
                name: LEADING_NAME,
                bytes: b"{}",
            },
            io::sink(),
        )
        .unwrap_err();

    assert!(matches!(error, TreeIdentityError::ReservedPath { .. }));
}

#[test]
fn a_tree_that_changes_after_its_digest_is_refused() {
    let source = TestDirectory::new("leading-changed");

    build_golden(source.path());

    let tree = ScannedTree::open(source.path(), &[], &LIMITS).unwrap();

    fs::write(source.join("top.txt"), b"TOP").unwrap();

    let error = tree
        .write_archive(
            &LeadingMember {
                name: LEADING_NAME,
                bytes: b"{}",
            },
            io::sink(),
        )
        .unwrap_err();

    assert!(matches!(error, TreeIdentityError::TreeChanged { .. }));
}

#[test]
fn an_archive_without_the_leading_member_first_is_refused() {
    let destination = TestDirectory::new("leading-absent");
    let mut bytes = raw(b"top.txt", b'0', 0o644, b"top");

    bytes.extend_from_slice(&raw(LEADING_NAME.as_bytes(), b'0', 0o644, b"{}"));
    bytes.extend_from_slice(&[0; 2 * BLOCK_BYTES]);

    let error = extract_archive_with_leading(
        Cursor::new(bytes.clone()),
        destination.path(),
        &LIMITS,
        &LEADING_SPEC,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        TreeIdentityError::LeadingMemberMissing { .. }
    ));
    assert!(matches!(
        read_leading_member(Cursor::new(bytes), &LEADING_SPEC),
        Err(TreeIdentityError::LeadingMemberMissing { .. })
    ));
    assert!(names(destination.path()).is_empty());
}

#[test]
fn the_leading_member_path_stays_reserved_during_extraction() {
    let destination = TestDirectory::new("leading-twice");
    let mut bytes = raw(LEADING_NAME.as_bytes(), b'0', 0o644, b"{}");

    bytes.extend_from_slice(&raw(b"Leading.JSON", b'0', 0o644, b"{}"));
    bytes.extend_from_slice(&[0; 2 * BLOCK_BYTES]);

    let error = extract_archive_with_leading(
        Cursor::new(bytes),
        destination.path(),
        &LIMITS,
        &LEADING_SPEC,
    )
    .unwrap_err();

    assert!(matches!(error, TreeIdentityError::CaseCollision { .. }));
}

#[test]
fn an_oversized_leading_member_is_refused() {
    let destination = TestDirectory::new("leading-large");
    let mut bytes = raw(LEADING_NAME.as_bytes(), b'0', 0o644, &[b' '; 2048]);

    bytes.extend_from_slice(&[0; 2 * BLOCK_BYTES]);

    let error = extract_archive_with_leading(
        Cursor::new(bytes),
        destination.path(),
        &LIMITS,
        &LEADING_SPEC,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        TreeIdentityError::LeadingMemberTooLarge { maximum: 1024, .. }
    ));
}
