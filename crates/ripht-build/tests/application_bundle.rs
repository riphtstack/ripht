#![cfg(unix)]

//! Application bundle determinism, hostile extraction, and cache races.
//!
//! The golden vector was computed by an independent implementation of the byte
//! layouts in the `tree_identity` and `application_bundle` module
//! documentation, not by this crate.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ripht_build::{
    APPLICATION_MANIFEST_MEMBER, ApplicationBundle, ApplicationBundleBuilder,
    ApplicationBundleError, ApplicationBundleId, ApplicationBundleLimits, ApplicationCache,
    ApplicationManifest, ExtractionDisposition, PathRefusal, TreeIdentityError, TreeLimit,
    UnarchivableReason, UnsupportedKind,
};
use ripht_runtime_manifest::PhpExtensionName;

mod support;

use support::TestDirectory;

const GOLDEN_TREE_SHA256: &str = "dfa43ceec90fcb3e56cb1090041328c425a89948d16823aef46775c4f6bcf3f0";
const GOLDEN_TAR_SHA256: &str = "95b11676558a9a917895e0aa822b4dfb745b08806991fc9c3a1b5c85238c14ec";
const GOLDEN_TAR_BYTES: usize = 5632;
const ENTRYPOINT: &str = "public/index.php";
const INDEX_PHP: &[u8] = b"<?php echo 'bundle-ok';\n";
const RUN_SCRIPT: &[u8] = b"#!/bin/sh\necho run\n";
const CRASH_CHILD_CACHE: &str = "RIPHT_APPLICATION_BUNDLE_CRASH_CACHE";
const BLOCK: usize = 512;

const LIMITS: ApplicationBundleLimits = ApplicationBundleLimits {
    max_entries: 1_000,
    max_depth: 16,
    max_file_bytes: 1 << 20,
    max_total_bytes: 8 << 20,
};

fn write_file(root: &Path, relative: &str, content: &[u8], mode: u32) {
    let path = root.join(relative);

    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

/// The tree the golden vector describes: two files and three directories.
fn write_golden_tree(root: &Path) {
    write_file(root, "public/index.php", INDEX_PHP, 0o644);
    write_file(root, "bin/run", RUN_SCRIPT, 0o755);
    fs::create_dir_all(root.join("empty")).unwrap();
}

fn extension(name: &str) -> PhpExtensionName {
    PhpExtensionName::new(name).unwrap()
}

fn builder(root: &Path) -> ApplicationBundleBuilder {
    ApplicationBundleBuilder::new(root, ENTRYPOINT, LIMITS)
        .php_extensions([extension("pdo"), extension("mbstring")])
}

fn build(builder: &ApplicationBundleBuilder) -> (Vec<u8>, ApplicationBundle) {
    let mut bytes = Vec::new();
    let bundle = builder.write_to(&mut bytes).unwrap();

    (bytes, bundle)
}

fn golden_bundle(scratch: &TestDirectory) -> (Vec<u8>, ApplicationBundle) {
    let source = scratch.join("golden-source");

    fs::create_dir(&source).unwrap();
    write_golden_tree(&source);

    build(&builder(&source))
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o7777
}

fn cache(directory: &TestDirectory) -> ApplicationCache {
    ApplicationCache::open(directory.join("cache"), LIMITS).unwrap()
}

fn cache_entries(cache: &ApplicationCache) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(cache.root())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();

    names.sort();

    names
}

fn stage_names(cache: &ApplicationCache) -> Vec<String> {
    cache_entries(cache)
        .into_iter()
        .filter(|name| name.starts_with(".stage-"))
        .collect()
}

fn replace_once(bytes: &[u8], from: &str, to: &str) -> Vec<u8> {
    assert_eq!(
        from.len(),
        to.len(),
        "a replacement keeps the archive aligned"
    );

    let position = bytes
        .windows(from.len())
        .position(|window| window == from.as_bytes())
        .unwrap_or_else(|| panic!("`{from}` is in the archive"));
    let mut edited = bytes.to_vec();

    edited[position..position + to.len()].copy_from_slice(to.as_bytes());

    edited
}

// Hand-made archives. The writer under test never emits a hostile entry, so
// these are written from the ustar layout directly.

fn put_octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");

    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

fn member(path: &[u8], typeflag: u8, mode: u32, content: &[u8], linkname: &[u8]) -> Vec<u8> {
    let mut block = [0_u8; BLOCK];

    block[..path.len()].copy_from_slice(path);
    put_octal(&mut block[100..108], u64::from(mode));
    put_octal(&mut block[108..116], 0);
    put_octal(&mut block[116..124], 0);
    put_octal(&mut block[124..136], content.len() as u64);
    put_octal(&mut block[136..148], 0);
    block[156] = typeflag;
    block[157..157 + linkname.len()].copy_from_slice(linkname);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    put_octal(&mut block[329..337], 0);
    put_octal(&mut block[337..345], 0);
    block[148..156].fill(b' ');

    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    let checksum = format!("{sum:06o}");

    block[148..154].copy_from_slice(checksum.as_bytes());
    block[154] = 0;
    block[155] = b' ';

    let mut out = block.to_vec();

    out.extend_from_slice(content);
    out.resize(BLOCK + content.len().div_ceil(BLOCK) * BLOCK, 0);

    out
}

fn file_member(path: &str, content: &[u8]) -> Vec<u8> {
    member(path.as_bytes(), b'0', 0o644, content, b"")
}

fn manifest_text(
    tree_sha256: &str,
    file_count: u64,
    entrypoint: &str,
    extensions: &[&str],
) -> String {
    let extensions = if extensions.is_empty() {
        "[]".to_owned()
    } else {
        let names: Vec<String> = extensions
            .iter()
            .map(|name| format!("    \"{name}\""))
            .collect();

        format!("[\n{}\n  ]", names.join(",\n"))
    };

    format!(
        "{{\n  \"schema\": \"ripht.application-bundle.v1\",\n  \"tree_sha256\": \"{tree_sha256}\",\n  \"file_count\": {file_count},\n  \"entrypoint\": \"{entrypoint}\",\n  \"php_extensions\": {extensions}\n}}"
    )
}

fn placeholder_manifest() -> Vec<u8> {
    file_member(
        APPLICATION_MANIFEST_MEMBER,
        manifest_text(&"0".repeat(64), 1, "index.php", &[]).as_bytes(),
    )
}

fn archive_of(members: &[Vec<u8>]) -> Vec<u8> {
    let mut archive: Vec<u8> = members.concat();

    archive.extend_from_slice(&[0; 2 * BLOCK]);

    archive
}

fn hostile(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut members = vec![placeholder_manifest()];

    members.extend_from_slice(entries);

    archive_of(&members)
}

fn refused(cache: &ApplicationCache, archive: &[u8]) -> ApplicationBundleError {
    let error = cache.extract(Cursor::new(archive)).unwrap_err();

    assert_eq!(
        cache_entries(cache),
        Vec::<String>::new(),
        "a refused archive leaves nothing in the cache"
    );

    error
}

// Determinism

#[test]
fn two_builds_are_byte_identical() {
    let scratch = TestDirectory::new("identical");
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_golden_tree(&source);

    let (first, first_bundle) = build(&builder(&source));
    let (second, second_bundle) = build(&builder(&source));

    assert_eq!(first, second);
    assert_eq!(first_bundle, second_bundle);
}

#[test]
fn creation_order_modes_and_timestamps_do_not_change_the_bytes() {
    let scratch = TestDirectory::new("ordering");
    let ordered = scratch.join("ordered");
    let shuffled = scratch.join("shuffled");

    fs::create_dir(&ordered).unwrap();
    fs::create_dir(&shuffled).unwrap();
    write_golden_tree(&ordered);

    fs::create_dir_all(shuffled.join("empty")).unwrap();
    write_file(&shuffled, "bin/run", RUN_SCRIPT, 0o700);
    write_file(&shuffled, "public/index.php", INDEX_PHP, 0o600);

    let earlier = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);

    File::options()
        .write(true)
        .open(shuffled.join("public/index.php"))
        .unwrap()
        .set_modified(earlier)
        .unwrap();

    let (from_ordered, _) = build(&builder(&ordered));
    let (from_shuffled, _) = build(
        &ApplicationBundleBuilder::new(&shuffled, ENTRYPOINT, LIMITS)
            .php_extensions([extension("mbstring")])
            .php_extensions([extension("pdo")]),
    );

    assert_eq!(from_ordered, from_shuffled);
}

#[test]
fn golden_bundle_matches_the_independent_implementation() {
    let scratch = TestDirectory::new("golden");
    let (bytes, bundle) = golden_bundle(&scratch);

    assert_eq!(bytes.len(), GOLDEN_TAR_BYTES);
    assert_eq!(bundle.id().as_str(), GOLDEN_TAR_SHA256);
    assert_eq!(bundle.manifest().tree_sha256(), GOLDEN_TREE_SHA256);
    assert_eq!(bundle.manifest().file_count(), 2);
    assert_eq!(bundle.manifest().entrypoint(), ENTRYPOINT);
    assert_eq!(
        bundle
            .manifest()
            .php_extensions()
            .iter()
            .map(PhpExtensionName::as_str)
            .collect::<Vec<_>>(),
        ["mbstring", "pdo"]
    );
}

#[test]
fn the_manifest_is_the_first_member_and_readable_alone() {
    let scratch = TestDirectory::new("manifest-first");
    let (bytes, bundle) = golden_bundle(&scratch);

    assert!(bytes.starts_with(APPLICATION_MANIFEST_MEMBER.as_bytes()));
    assert_eq!(
        ApplicationManifest::from_archive(Cursor::new(&bytes)).unwrap(),
        *bundle.manifest()
    );
}

#[test]
fn the_manifest_is_not_part_of_the_extracted_tree_or_its_digest() {
    let scratch = TestDirectory::new("excluded");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let application = cache.extract(Cursor::new(&bytes)).unwrap();

    assert!(
        !application
            .root()
            .join(APPLICATION_MANIFEST_MEMBER)
            .exists()
    );
    assert_eq!(
        fs::read_dir(application.root()).unwrap().count(),
        3,
        "bin, empty, public"
    );
    cache
        .ensure_valid(application.id(), bundle.manifest())
        .unwrap();
}

#[test]
fn executable_bits_and_contents_round_trip() {
    let scratch = TestDirectory::new("round-trip");
    let (bytes, _) = golden_bundle(&scratch);
    let application = cache(&scratch).extract(Cursor::new(&bytes)).unwrap();
    let mode = |relative: &str| {
        fs::metadata(application.root().join(relative))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };

    assert_eq!(mode("bin/run"), 0o755);
    assert_eq!(mode("public/index.php"), 0o644);
    assert_eq!(mode("public"), 0o755);
    assert_eq!(
        fs::read(application.root().join("bin/run")).unwrap(),
        RUN_SCRIPT
    );
    assert_eq!(
        fs::read(application.root().join(ENTRYPOINT)).unwrap(),
        INDEX_PHP
    );
    assert!(application.root().join("empty").is_dir());
}

// Build refusals

fn build_error(scratch: &TestDirectory, prepare: impl FnOnce(&Path)) -> ApplicationBundleError {
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_file(&source, ENTRYPOINT, INDEX_PHP, 0o644);
    prepare(&source);

    ApplicationBundleBuilder::new(&source, ENTRYPOINT, LIMITS)
        .write_to(io::sink())
        .unwrap_err()
}

#[test]
fn non_ascii_names_are_refused() {
    let scratch = TestDirectory::new("non-ascii");
    let error = build_error(&scratch, |source| {
        write_file(source, "caf\u{e9}.php", b"<?php", 0o644);
    });

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::InvalidPath {
            reason: PathRefusal::NonAscii,
            ..
        })
    ));
}

#[test]
fn paths_over_255_bytes_are_refused() {
    let scratch = TestDirectory::new("long-path");
    let error = build_error(&scratch, |source| {
        let component = "d".repeat(60);
        let deep = format!("{component}/{component}/{component}/{component}/{component}/file.php");

        write_file(source, &deep, b"<?php", 0o644);
    });

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::Unarchivable {
            reason: UnarchivableReason::PathTooLong,
            ..
        })
    ));
}

#[test]
fn symlinks_in_the_source_tree_are_refused() {
    let scratch = TestDirectory::new("source-symlink");
    let error = build_error(&scratch, |source| {
        symlink("public/index.php", source.join("alias.php")).unwrap();
    });

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::Symlink,
            ..
        })
    ));
}

#[test]
fn an_excluded_directory_stays_out_whatever_it_holds() {
    let scratch = TestDirectory::new("excluded");
    let (without, _) = golden_bundle(&scratch);
    let source = scratch.join("golden-source");

    write_file(&source, "vendor/bin/tool", RUN_SCRIPT, 0o755);
    symlink("tool", source.join("vendor/bin/alias")).unwrap();
    fs::create_dir_all(source.join("vendor/binary")).unwrap();

    let (bytes, bundle) = build(&builder(&source).exclude("vendor/bin"));
    let extracted = cache(&scratch).extract(bytes.as_slice()).unwrap();

    assert_eq!(bundle.manifest().file_count(), 2);
    assert!(!extracted.root().join("vendor/bin").exists());
    assert!(extracted.root().join("vendor/binary").is_dir());

    let (bytes, _) = build(&builder(&source).exclude("vendor").exclude("missing"));
    assert_eq!(bytes, without);
}

#[test]
fn an_exclusion_that_no_entry_can_match_is_refused() {
    let scratch = TestDirectory::new("exclusion");
    golden_bundle(&scratch);
    let source = scratch.join("golden-source");

    for path in ["public/", "./public", "/public", ""] {
        let error = builder(&source)
            .exclude(path)
            .write_to(io::sink())
            .unwrap_err();

        assert!(
            matches!(
                &error,
                ApplicationBundleError::Tree(TreeIdentityError::InvalidPath { path: refused, .. })
                    if refused == path
            ),
            "{path:?}: {error:?}"
        );
    }
}

#[test]
fn the_manifest_path_is_reserved_in_any_case() {
    for name in [APPLICATION_MANIFEST_MEMBER, "Ripht-Bundle.JSON"] {
        let scratch = TestDirectory::new("reserved");
        let error = build_error(&scratch, |source| {
            write_file(source, name, b"{}", 0o644);
        });

        assert!(
            matches!(
                error,
                ApplicationBundleError::Tree(TreeIdentityError::ReservedPath { .. })
            ),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn a_bad_entrypoint_is_refused() {
    let scratch = TestDirectory::new("entrypoint");
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_file(&source, ENTRYPOINT, INDEX_PHP, 0o644);

    for hostile in ["../index.php", "/public/index.php", "", "public//index.php"] {
        let error = ApplicationBundleBuilder::new(&source, hostile, LIMITS)
            .write_to(io::sink())
            .unwrap_err();

        assert!(
            matches!(error, ApplicationBundleError::InvalidEntrypoint { .. }),
            "{hostile:?}: {error:?}"
        );
    }

    for absent in ["public/other.php", "public"] {
        let error = ApplicationBundleBuilder::new(&source, absent, LIMITS)
            .write_to(io::sink())
            .unwrap_err();

        assert!(
            matches!(error, ApplicationBundleError::EntrypointMissing { .. }),
            "{absent:?}: {error:?}"
        );
    }
}

#[test]
fn build_limits_are_enforced() {
    let scratch = TestDirectory::new("build-limits");
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_golden_tree(&source);

    let refuse = |limits: ApplicationBundleLimits| {
        ApplicationBundleBuilder::new(&source, ENTRYPOINT, limits)
            .write_to(io::sink())
            .unwrap_err()
    };

    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_entries: 2,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::Entries,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_file_bytes: 4,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::FileBytes,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_total_bytes: 8,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::TotalBytes,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_depth: 1,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::Depth,
            ..
        })
    ));
}

// Hostile extraction

#[test]
fn traversal_is_refused() {
    let scratch = TestDirectory::new("traversal");
    let cache = cache(&scratch);
    let error = refused(&cache, &hostile(&[file_member("../evil.php", b"<?php")]));

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::InvalidPath {
            reason: PathRefusal::ParentDirectory,
            ..
        })
    ));
    assert!(!scratch.join("evil.php").exists());
}

#[test]
fn absolute_paths_are_refused() {
    let scratch = TestDirectory::new("absolute");
    let cache = cache(&scratch);
    let target = std::env::temp_dir().join(format!("ripht-abs-{}", std::process::id()));
    let target_text = target.to_str().unwrap();

    assert!(target_text.len() <= 100, "the path fits a ustar name field");

    let error = refused(&cache, &hostile(&[file_member(target_text, b"<?php")]));
    let written = target.exists();

    let _ = fs::remove_file(&target);

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::InvalidPath {
            reason: PathRefusal::Absolute,
            ..
        })
    ));
    assert!(!written, "nothing was written outside the cache");
}

#[test]
fn a_symlink_entry_and_the_escape_through_it_are_refused() {
    let scratch = TestDirectory::new("symlink");
    let cache = cache(&scratch);
    let outside = scratch.join("outside");

    fs::create_dir(&outside).unwrap();

    // From the stage, `../../outside` is the directory beside the cache root.
    let error = refused(
        &cache,
        &hostile(&[
            member(b"link", b'2', 0o777, b"", b"../../outside"),
            file_member("link/escaped.php", b"<?php"),
        ]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::Symlink,
            ..
        })
    ));
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_hard_link_entry_is_refused() {
    let scratch = TestDirectory::new("hardlink");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &hostile(&[
            file_member("a.php", b"<?php"),
            member(b"b.php", b'1', 0o644, b"", b"a.php"),
        ]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::UnsupportedEntry {
            kind: UnsupportedKind::HardLink,
            ..
        })
    ));
}

#[test]
fn conflicting_duplicate_entries_are_refused() {
    let scratch = TestDirectory::new("duplicate");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &hostile(&[
            file_member("index.php", b"<?php echo 1;"),
            file_member("index.php", b"<?php echo 2;"),
        ]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::DuplicateEntry { .. })
    ));
}

#[test]
fn names_that_differ_only_by_case_are_refused() {
    let scratch = TestDirectory::new("case-fold");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &hostile(&[
            file_member("Index.php", b"<?php"),
            file_member("index.php", b"<?php"),
        ]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::CaseCollision { .. })
    ));
}

#[test]
fn a_later_entry_at_the_manifest_path_is_refused() {
    let scratch = TestDirectory::new("manifest-twice");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &hostile(&[file_member(APPLICATION_MANIFEST_MEMBER, b"{}")]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::DuplicateEntry { .. })
    ));
}

#[test]
fn non_ascii_entries_are_refused_on_extraction() {
    let scratch = TestDirectory::new("extract-non-ascii");
    let cache = cache(&scratch);
    let error = refused(&cache, &hostile(&[file_member("caf\u{e9}.php", b"<?php")]));

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::InvalidPath {
            reason: PathRefusal::NonAscii,
            ..
        })
    ));
}

#[test]
fn a_missing_manifest_is_refused() {
    let scratch = TestDirectory::new("no-manifest");
    let cache = cache(&scratch);
    let error = refused(&cache, &archive_of(&[file_member("index.php", b"<?php")]));

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::LeadingMemberMissing { .. })
    ));
}

#[test]
fn a_manifest_that_is_not_first_is_refused() {
    let scratch = TestDirectory::new("manifest-late");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &archive_of(&[file_member("index.php", b"<?php"), placeholder_manifest()]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::LeadingMemberMissing { .. })
    ));
}

#[test]
fn an_empty_archive_is_refused() {
    let scratch = TestDirectory::new("empty-archive");
    let cache = cache(&scratch);
    let error = refused(&cache, &archive_of(&[]));

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::LeadingMemberMissing { .. })
    ));
}

#[test]
fn an_oversized_manifest_is_refused() {
    let scratch = TestDirectory::new("big-manifest");
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &archive_of(&[file_member(
            APPLICATION_MANIFEST_MEMBER,
            &vec![b' '; 70 * 1024],
        )]),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::LeadingMemberTooLarge { .. })
    ));
}

#[test]
fn a_manifest_schema_mismatch_is_refused() {
    let scratch = TestDirectory::new("schema");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &replace_once(
            &bytes,
            "ripht.application-bundle.v1",
            "ripht.application-bundle.v0",
        ),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::ManifestSchemaMismatch { .. }
    ));
}

#[test]
fn a_manifest_that_is_not_canonical_is_refused() {
    let scratch = TestDirectory::new("canonical");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &replace_once(&bytes, "{\n  \"schema\"", "{\n\t \"schema\""),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::ManifestNotCanonical
    ));
}

#[test]
fn a_manifest_with_an_unknown_field_is_refused() {
    let scratch = TestDirectory::new("unknown-field");
    let cache = cache(&scratch);
    let text =
        manifest_text(&"0".repeat(64), 1, "index.php", &[]).replace("\n}", ",\n  \"extra\": 1\n}");
    let error = refused(
        &cache,
        &archive_of(&[
            file_member(APPLICATION_MANIFEST_MEMBER, text.as_bytes()),
            file_member("index.php", b"<?php"),
        ]),
    );

    assert!(matches!(error, ApplicationBundleError::ManifestJson(_)));
}

#[test]
fn manifest_extension_names_must_be_valid_and_sorted() {
    let scratch = TestDirectory::new("extensions");
    let cache = cache(&scratch);
    let with = |extensions: &[&str]| {
        let text = manifest_text(&"0".repeat(64), 1, "index.php", extensions);

        archive_of(&[
            file_member(APPLICATION_MANIFEST_MEMBER, text.as_bytes()),
            file_member("index.php", b"<?php"),
        ])
    };

    assert!(matches!(
        refused(&cache, &with(&["Not-Valid"])),
        ApplicationBundleError::ManifestJson(_)
    ));
    assert!(matches!(
        refused(&cache, &with(&["pdo", "mbstring"])),
        ApplicationBundleError::ManifestNotCanonical
    ));
    assert!(matches!(
        refused(&cache, &with(&["pdo", "pdo"])),
        ApplicationBundleError::ManifestNotCanonical
    ));
}

#[test]
fn a_tree_digest_that_differs_from_the_manifest_is_refused() {
    let scratch = TestDirectory::new("digest");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &replace_once(&bytes, GOLDEN_TREE_SHA256, &"0".repeat(64)),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::DigestMismatch { .. })
    ));
}

#[test]
fn a_file_count_that_differs_from_the_manifest_is_refused() {
    let scratch = TestDirectory::new("file-count");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &replace_once(&bytes, "\"file_count\": 2", "\"file_count\": 3"),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::ManifestFileCount {
            expected: 3,
            actual: 2
        }
    ));
}

#[test]
fn an_entrypoint_missing_from_the_archive_is_refused() {
    let scratch = TestDirectory::new("entrypoint-missing");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(
        &cache,
        &replace_once(&bytes, "\"public/index.php\"", "\"public/other.php\""),
    );

    assert!(matches!(
        error,
        ApplicationBundleError::EntrypointMissing { .. }
    ));
}

#[test]
fn an_archive_over_the_limits_is_refused() {
    let scratch = TestDirectory::new("extract-limits");
    let (bytes, _) = golden_bundle(&scratch);
    let refuse = |limits: ApplicationBundleLimits| {
        let directory = TestDirectory::new("extract-limits-cache");
        let cache = ApplicationCache::open(directory.join("cache"), limits).unwrap();

        refused(&cache, &bytes)
    };

    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_entries: 2,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::Entries,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_file_bytes: 4,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::FileBytes,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_total_bytes: 8,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::TotalBytes,
            ..
        })
    ));
    assert!(matches!(
        refuse(ApplicationBundleLimits {
            max_depth: 1,
            ..LIMITS
        }),
        ApplicationBundleError::Tree(TreeIdentityError::LimitExceeded {
            limit: TreeLimit::Depth,
            ..
        })
    ));
}

#[test]
fn a_truncated_archive_is_refused() {
    let scratch = TestDirectory::new("truncated");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(&cache, &bytes[..bytes.len() / 2]);

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(
            TreeIdentityError::ArchiveRead(_)
                | TreeIdentityError::TruncatedEntry { .. }
                | TreeIdentityError::MissingTerminator
        )
    ));
}

#[test]
fn an_archive_without_its_end_marker_is_refused() {
    let scratch = TestDirectory::new("no-terminator");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let error = refused(&cache, &bytes[..bytes.len() - 2 * BLOCK]);

    assert!(matches!(
        error,
        ApplicationBundleError::Tree(TreeIdentityError::MissingTerminator)
    ));
}

#[test]
fn data_after_the_end_marker_is_refused() {
    let scratch = TestDirectory::new("trailing");
    let (mut bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);

    bytes.extend_from_slice(b"trailing");

    assert!(matches!(
        refused(&cache, &bytes),
        ApplicationBundleError::Tree(TreeIdentityError::TrailingData)
    ));
}

// Cache behavior

#[test]
fn extraction_publishes_under_the_bundle_identity_and_then_reuses_it() {
    struct MustNotRead;

    impl Read for MustNotRead {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            panic!("a cache hit does not read the archive");
        }
    }

    let scratch = TestDirectory::new("publish");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let first = cache.extract(Cursor::new(&bytes)).unwrap();
    let second = cache.extract(Cursor::new(&bytes)).unwrap();
    let hit = cache.extract_expecting(bundle.id(), MustNotRead).unwrap();

    assert_eq!(first.disposition(), ExtractionDisposition::Published);
    assert_eq!(first.id(), bundle.id());
    assert_eq!(first.root(), cache.path_of(bundle.id()));
    assert_eq!(second.disposition(), ExtractionDisposition::Reused);
    assert_eq!(hit.disposition(), ExtractionDisposition::Reused);
    assert_eq!(hit.root(), first.root());
    assert_eq!(cache_entries(&cache), [bundle.id().to_string()]);
}

#[test]
fn extract_expecting_refuses_a_different_archive() {
    let scratch = TestDirectory::new("expecting");
    let (bytes, _) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let other = ApplicationBundleId::parse("1".repeat(64)).unwrap();
    let error = cache
        .extract_expecting(&other, Cursor::new(&bytes))
        .unwrap_err();

    assert!(matches!(
        error,
        ApplicationBundleError::IdentityMismatch { .. }
    ));
    assert_eq!(cache_entries(&cache), Vec::<String>::new());
}

#[test]
fn a_cache_hit_trusts_the_name_and_verify_reads_the_tree() {
    let scratch = TestDirectory::new("verify");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let application = cache.extract(Cursor::new(&bytes)).unwrap();

    fs::write(application.root().join(ENTRYPOINT), b"<?php echo 'edited';").unwrap();

    let hit = cache
        .extract_expecting(bundle.id(), Cursor::new(Vec::new()))
        .unwrap();

    assert_eq!(hit.disposition(), ExtractionDisposition::Reused);
    assert!(matches!(
        cache.ensure_valid(bundle.id(), bundle.manifest()),
        Err(ApplicationBundleError::Tree(
            TreeIdentityError::DigestMismatch { .. }
        ))
    ));
}

#[test]
fn a_file_at_the_bundle_path_is_not_taken_for_a_bundle() {
    let scratch = TestDirectory::new("occupied");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);

    fs::write(cache.path_of(bundle.id()), b"not a directory").unwrap();

    assert!(matches!(
        cache.extract(Cursor::new(&bytes)),
        Err(ApplicationBundleError::CacheEntryNotDirectory { .. })
    ));
    assert_eq!(stage_names(&cache), Vec::<String>::new());
}

#[test]
fn a_new_cache_root_is_private_to_its_creator() {
    let scratch = TestDirectory::new("root-mode");
    let cache = cache(&scratch);

    assert_eq!(mode_of(cache.root()), 0o700);
}

#[test]
fn a_group_writable_cache_root_is_refused() {
    let scratch = TestDirectory::new("group-root");
    let root = scratch.join("cache");

    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();

    let error = ApplicationCache::open(&root, LIMITS).unwrap_err();

    assert!(
        matches!(
            error,
            ApplicationBundleError::CacheRootUntrusted { mode: 0o770, .. }
        ),
        "{error}"
    );

    fs::set_permissions(&root, fs::Permissions::from_mode(0o702)).unwrap();

    assert!(matches!(
        ApplicationCache::open(&root, LIMITS),
        Err(ApplicationBundleError::CacheRootUntrusted { mode: 0o702, .. })
    ));

    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(ApplicationCache::open(&root, LIMITS).is_ok());
}

#[test]
fn a_cache_root_owned_by_another_user_is_refused() {
    let scratch = TestDirectory::new("foreign-root");
    let effective = fs::metadata(scratch.path()).unwrap().uid();
    let root_directory = Path::new("/");

    if fs::metadata(root_directory).unwrap().uid() == effective {
        // The file system root belongs to this user, so no directory that
        // another user owns is reachable without privileges.
        return;
    }

    let error = ApplicationCache::open(root_directory, LIMITS).unwrap_err();

    assert!(
        matches!(
            error,
            ApplicationBundleError::CacheRootUntrusted { owner, effective_uid, .. }
                if owner != effective && effective_uid == effective
        ),
        "{error}"
    );
}

#[test]
fn an_untrusted_preferred_root_falls_back_and_reports_both_when_none_is_usable() {
    let scratch = TestDirectory::new("untrusted-fallback");
    let group_writable = scratch.join("shared");

    fs::create_dir(&group_writable).unwrap();
    fs::set_permissions(&group_writable, fs::Permissions::from_mode(0o775)).unwrap();

    let fallback = scratch.join("private");
    let cache = ApplicationCache::open_with_fallback(&group_writable, &fallback, LIMITS).unwrap();

    assert_eq!(cache.root(), fallback);

    let error =
        ApplicationCache::open_with_fallback(&group_writable, &group_writable, LIMITS).unwrap_err();

    assert!(
        matches!(
            &error,
            ApplicationBundleError::NoUsableCacheRoot { preferred, fallback }
                if matches!(**preferred, ApplicationBundleError::CacheRootUntrusted { .. })
                    && matches!(**fallback, ApplicationBundleError::CacheRootUntrusted { .. })
        ),
        "{error}"
    );
}

#[test]
fn a_group_or_other_writable_entry_is_refused_on_a_cache_hit() {
    let scratch = TestDirectory::new("writable-entry");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let application = cache.extract(Cursor::new(&bytes)).unwrap();

    for mode in [0o775, 0o757, 0o777] {
        fs::set_permissions(application.root(), fs::Permissions::from_mode(mode)).unwrap();

        let error = cache
            .extract_expecting(bundle.id(), Cursor::new(Vec::new()))
            .unwrap_err();

        assert!(
            matches!(
                error,
                ApplicationBundleError::CacheEntryUntrusted { mode: reported, .. }
                    if reported == mode
            ),
            "{mode:o}: {error}"
        );
    }

    fs::set_permissions(application.root(), fs::Permissions::from_mode(0o755)).unwrap();

    let hit = cache
        .extract_expecting(bundle.id(), Cursor::new(Vec::new()))
        .unwrap();

    assert_eq!(hit.disposition(), ExtractionDisposition::Reused);
}

#[test]
fn a_planted_entry_is_refused_when_the_extractor_loses_the_publication_race() {
    let scratch = TestDirectory::new("planted-loser");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);
    let planted = cache.path_of(bundle.id());

    fs::create_dir(&planted).unwrap();
    fs::write(planted.join("placeholder"), b"x").unwrap();
    fs::set_permissions(&planted, fs::Permissions::from_mode(0o777)).unwrap();

    let error = cache.extract(Cursor::new(&bytes)).unwrap_err();

    assert!(
        matches!(error, ApplicationBundleError::CacheEntryUntrusted { .. }),
        "{error}"
    );
    assert_eq!(stage_names(&cache), Vec::<String>::new());
}

#[test]
fn concurrent_extractors_converge_on_one_directory() {
    const THREADS: usize = 8;

    let scratch = TestDirectory::new("concurrent");
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_file(&source, ENTRYPOINT, INDEX_PHP, 0o644);

    for index in 0..200 {
        write_file(
            &source,
            &format!("data/file-{index}.txt"),
            &vec![b'x'; 4096],
            0o644,
        );
    }

    let (bytes, bundle) = build(&builder(&source));
    let cache = Arc::new(cache(&scratch));
    let bytes = Arc::new(bytes);
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let cache = Arc::clone(&cache);
            let bytes = Arc::clone(&bytes);
            let barrier = Arc::clone(&barrier);

            thread::spawn(move || {
                barrier.wait();

                cache.extract(Cursor::new(bytes.as_slice()))
            })
        })
        .collect();
    let applications: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect();
    let published = applications
        .iter()
        .filter(|application| application.disposition() == ExtractionDisposition::Published)
        .count();

    assert_eq!(published, 1, "exactly one extractor publishes");
    assert!(
        applications
            .iter()
            .all(|application| application.root() == cache.path_of(bundle.id()))
    );
    assert_eq!(
        cache_entries(&cache),
        [bundle.id().to_string()],
        "every loser removed its stage and its lock"
    );
    cache.ensure_valid(bundle.id(), bundle.manifest()).unwrap();
}

#[test]
fn the_sweep_removes_dead_stages_and_spares_a_held_one() {
    let scratch = TestDirectory::new("sweep");
    let cache = cache(&scratch);
    let root = cache.root();

    fs::create_dir(root.join(".stage-dead-1")).unwrap();
    fs::write(root.join(".stage-dead-1/partial.php"), b"<?php").unwrap();
    fs::write(root.join(".stage-dead-1.lock"), b"").unwrap();
    fs::create_dir(root.join(".stage-without-lock-2")).unwrap();
    fs::write(root.join(".stage-lock-only-3.lock"), b"").unwrap();
    fs::write(root.join("unrelated.txt"), b"keep").unwrap();

    fs::create_dir(root.join(".stage-live-4")).unwrap();

    let live = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(root.join(".stage-live-4.lock"))
        .unwrap();

    live.lock().unwrap();

    assert_eq!(cache.remove_orphaned_stages().unwrap(), 3);
    assert_eq!(
        cache_entries(&cache),
        [".stage-live-4", ".stage-live-4.lock", "unrelated.txt"]
    );

    drop(live);

    assert_eq!(cache.remove_orphaned_stages().unwrap(), 1);
    assert_eq!(cache_entries(&cache), ["unrelated.txt"]);
}

#[test]
fn an_extraction_sweeps_the_stage_a_dead_extractor_left() {
    let scratch = TestDirectory::new("sweep-on-extract");
    let (bytes, bundle) = golden_bundle(&scratch);
    let cache = cache(&scratch);

    fs::create_dir(cache.root().join(".stage-dead-1")).unwrap();
    fs::write(cache.root().join(".stage-dead-1.lock"), b"").unwrap();
    cache.extract(Cursor::new(&bytes)).unwrap();

    assert_eq!(cache_entries(&cache), [bundle.id().to_string()]);
}

/// The child half of the crash test: extracts from standard input and never
/// finishes, because the parent withholds the end of the archive.
#[test]
fn crash_child_extraction() {
    let Some(root) = std::env::var_os(CRASH_CHILD_CACHE) else {
        return;
    };
    let cache = ApplicationCache::open(root, LIMITS).unwrap();

    let _ = cache.extract(io::stdin().lock());
}

fn count_files(directory: &Path) -> usize {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };

    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => count_files(&entry.path()),
            Ok(kind) if kind.is_file() => 1,
            _ => 0,
        })
        .sum()
}

#[test]
fn an_extractor_killed_before_the_rename_publishes_nothing() {
    let scratch = TestDirectory::new("crash");
    let source = scratch.join("source");

    fs::create_dir(&source).unwrap();
    write_file(&source, ENTRYPOINT, INDEX_PHP, 0o644);

    for index in 0..20 {
        write_file(
            &source,
            &format!("data/file-{index}.txt"),
            b"payload",
            0o644,
        );
    }

    let (bytes, bundle) = build(&builder(&source));
    let cache = cache(&scratch);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child_extraction", "--test-threads=1"])
        .env(CRASH_CHILD_CACHE, cache.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();

    // Everything except the second end-of-archive block: the child writes the
    // whole tree into its stage, then waits for the rest of the archive.
    stdin.write_all(&bytes[..bytes.len() - BLOCK]).unwrap();
    stdin.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    let stage = loop {
        let staged = stage_names(&cache)
            .into_iter()
            .find(|name| !name.ends_with(".lock"))
            .map(|name| cache.root().join(name));

        if let Some(stage) = staged
            && count_files(&stage) == 21
        {
            break stage;
        }

        assert!(
            Instant::now() < deadline,
            "the child never filled its stage"
        );
        thread::sleep(Duration::from_millis(20));
    };

    child.kill().unwrap();
    child.wait().unwrap();
    drop(stdin);

    assert!(stage.is_dir(), "the killed extractor left its stage");
    assert!(
        !cache.path_of(bundle.id()).exists(),
        "no content-addressed directory is visible"
    );
    assert_eq!(cache.remove_orphaned_stages().unwrap(), 1);
    assert_eq!(cache_entries(&cache), Vec::<String>::new());

    let application = cache.extract(Cursor::new(&bytes)).unwrap();

    assert_eq!(application.disposition(), ExtractionDisposition::Published);
    assert_eq!(cache_entries(&cache), [bundle.id().to_string()]);
}

#[test]
fn a_read_only_preferred_root_falls_back_to_the_supplied_root() {
    let scratch = TestDirectory::new("fallback");
    let locked = scratch.join("locked");

    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    if File::create(locked.join("probe")).is_ok() {
        // The permission bits do not bind this user, so the directory is not
        // read-only for it.
        return;
    }

    let fallback = scratch.join("fallback-root");
    let cache =
        ApplicationCache::open_with_fallback(locked.join("app-cache"), &fallback, LIMITS).unwrap();

    assert_eq!(cache.root(), fallback);

    let usable =
        ApplicationCache::open_with_fallback(scratch.join("preferred"), &fallback, LIMITS).unwrap();

    assert_eq!(usable.root(), scratch.join("preferred"));

    let error =
        ApplicationCache::open_with_fallback(locked.join("first"), locked.join("second"), LIMITS)
            .unwrap_err();

    assert!(matches!(
        error,
        ApplicationBundleError::NoUsableCacheRoot { .. }
    ));
}

#[test]
fn a_published_bundle_opens_without_a_write() {
    let scratch = TestDirectory::new("published");
    let (bytes, bundle) = golden_bundle(&scratch);
    let root = scratch.join("cache");
    let open = || ApplicationCache::open_published(&root, bundle.id(), LIMITS).unwrap();

    assert!(open().is_none());
    assert!(!root.exists());

    let cache = ApplicationCache::open(&root, LIMITS).unwrap();
    assert!(open().is_none());

    cache.extract(bytes.as_slice()).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(open().unwrap().root(), root);

    fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(open().is_none());
}

#[test]
fn bundle_identity_text_is_validated() {
    assert!(ApplicationBundleId::parse("a".repeat(64)).is_ok());

    for invalid in ["", "abc", &"A".repeat(64), &"g".repeat(64), &"a".repeat(65)] {
        assert!(ApplicationBundleId::parse(invalid).is_err(), "{invalid:?}");
    }
}
