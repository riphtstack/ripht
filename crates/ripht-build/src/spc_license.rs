//! Importing third-party license notices exported by `static-php-cli dump-license`.
//!
//! [`ingest_static_php_cli_licenses`] checks `SUMMARY.json` and every
//! `<artifact>_LICENSE.txt` file against the [`RuntimeBuildLock`], copies the
//! verified notices into a clean `notices/` directory, and returns the
//! validated `RuntimeLicenseManifest`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
#[cfg(unix)]
use std::fs::{Metadata, symlink_metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(windows)]
use cap_fs_ext::MetadataExt as _;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
#[cfg(windows)]
use cap_std::fs::Metadata;
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as _;
use cap_std::fs::{Dir, OpenOptions as CapOpenOptions};
#[cfg(unix)]
use cap_std::fs::{Metadata as CapMetadata, MetadataExt};
use ripht_runtime_manifest::{
    LicenseBundleError, LicenseManifestCreateError, RuntimeLicenseEntry, RuntimeLicenseManifest,
    RuntimeProfileError, RuntimeProfileMetadata,
};
use serde::de::{Error as _, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(windows)]
use crate::windows_file::{
    FileSnapshot, file_metadata, snapshot, snapshot as cap_snapshot, symlink_metadata,
};
use crate::{
    RuntimeBuildLock, RuntimeBuildLockError, RuntimeBuildLockJsonError,
    RuntimePublicationInputsError, directory_sync, validate_runtime_publication_inputs,
};

const SUMMARY_FILE: &str = "SUMMARY.json";
const MAX_SUMMARY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SUMMARY_ARTIFACTS: usize = 4_096;
const MAX_NOTICE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_NOTICE_SET_BYTES: u64 = 256 * 1024 * 1024;

/// Verifies and copies a `static-php-cli dump-license` export into a clean
/// `notices/` directory and returns the validated `RuntimeLicenseManifest`.
///
/// `provider_license_root` is the directory written by `dump-license`.
/// `notices_root` must not exist yet. Every artifact in `build_lock` must have
/// a matching license entry and non-empty notice file; extra files, symlinks,
/// and hard links are rejected.
pub fn ingest_static_php_cli_licenses(
    build_lock: &RuntimeBuildLock,
    runtime_profile: &RuntimeProfileMetadata,
    provider_license_root: &Path,
    notices_root: &Path,
) -> Result<RuntimeLicenseManifest, StaticPhpCliLicenseError> {
    validate_inputs(build_lock, runtime_profile)?;
    let provider = open_directory(provider_license_root)?;

    let summary_path = provider_license_root.join(SUMMARY_FILE);
    let summary_bytes = read_verified_file(
        &provider,
        SUMMARY_FILE.as_ref(),
        &summary_path,
        MAX_SUMMARY_BYTES,
    )?;
    let summary: ProviderLicenseSummary =
        serde_json::from_slice(&summary_bytes).map_err(|source| {
            StaticPhpCliLicenseError::InvalidSummary {
                path: summary_path,
                source,
            }
        })?;
    let licenses = validate_summary(build_lock, summary.artifacts)?;

    validate_provider_directory(&provider, provider_license_root, licenses.keys())?;
    let notices = open_notices(&provider, provider_license_root, licenses)?;
    let mut destination = create_destination(notices_root)?;
    let entries = copy_notices(&destination.directory, notices_root, notices)?;
    let manifest =
        RuntimeLicenseManifest::new(runtime_profile, build_lock.provider().clone(), entries)
            .map_err(StaticPhpCliLicenseError::Manifest)?;

    validate_runtime_publication_inputs(build_lock, &manifest)?;
    validate_destination(&destination.directory, notices_root, &manifest)?;
    manifest
        .validate_bundle(runtime_profile, notices_root)
        .map_err(StaticPhpCliLicenseError::Bundle)?;
    destination.verify_binding()?;
    validate_destination(&destination.directory, notices_root, &manifest)?;
    sync_directory(&destination.directory, notices_root)?;
    destination.keep();

    Ok(manifest)
}

fn validate_inputs(
    build_lock: &RuntimeBuildLock,
    runtime_profile: &RuntimeProfileMetadata,
) -> Result<(), StaticPhpCliLicenseError> {
    build_lock.validate()?;
    runtime_profile
        .validate()
        .map_err(StaticPhpCliLicenseError::RuntimeProfile)?;

    let expected = build_lock.sha256()?;
    if runtime_profile.build_lock_sha256() != expected {
        return Err(StaticPhpCliLicenseError::BuildLockMismatch {
            expected,
            found: runtime_profile.build_lock_sha256().to_string(),
        });
    }

    let provenance = runtime_profile.provenance();
    let provider = build_lock.provider();
    if provenance.provider() != provider.provider()
        || provenance.provider_version() != Some(provider.version())
    {
        return Err(StaticPhpCliLicenseError::ProviderMismatch);
    }

    Ok(())
}

fn validate_summary(
    build_lock: &RuntimeBuildLock,
    artifacts: SummaryArtifacts,
) -> Result<BTreeMap<String, String>, StaticPhpCliLicenseError> {
    let expected = build_lock
        .artifacts()
        .iter()
        .map(|artifact| artifact.name())
        .collect::<BTreeSet<_>>();
    let mut licenses = BTreeMap::new();

    for (artifact, entry) in artifacts.0 {
        if !expected.contains(artifact.as_str()) {
            return Err(StaticPhpCliLicenseError::UnexpectedArtifact { artifact });
        }
        if licenses.insert(artifact.clone(), entry.license).is_some() {
            return Err(StaticPhpCliLicenseError::DuplicateArtifact { artifact });
        }
    }

    if let Some(artifact) = expected
        .into_iter()
        .find(|artifact| !licenses.contains_key(*artifact))
    {
        return Err(StaticPhpCliLicenseError::MissingArtifact {
            artifact: artifact.to_string(),
        });
    }

    Ok(licenses)
}

fn validate_provider_directory<'a>(
    directory: &Dir,
    root: &Path,
    artifacts: impl Iterator<Item = &'a String>,
) -> Result<(), StaticPhpCliLicenseError> {
    let expected = artifacts
        .map(|artifact| format!("{artifact}_LICENSE.txt"))
        .collect::<BTreeSet<_>>();
    let mut observed = BTreeSet::new();
    let entries = directory
        .entries()
        .map_err(|source| io_error("read", root, source))?;

    for entry in entries {
        let entry = entry.map_err(|source| io_error("read", root, source))?;
        let path = root.join(entry.file_name());
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| StaticPhpCliLicenseError::NonUtf8Path { path: path.clone() })?;
        let file_type = entry
            .file_type()
            .map_err(|source| io_error("inspect", &path, source))?;

        if file_type.is_symlink() || !file_type.is_file() {
            return Err(StaticPhpCliLicenseError::UnsafeProviderPath { path });
        }
        if name == SUMMARY_FILE {
            continue;
        }
        if is_indexed_notice(&name) {
            return Err(StaticPhpCliLicenseError::MultipleNoticesUnsupported { path });
        }
        if !expected.contains(&name) {
            return Err(StaticPhpCliLicenseError::UnexpectedProviderFile { path });
        }
        observed.insert(name);
    }

    if let Some(name) = expected.difference(&observed).next() {
        return Err(StaticPhpCliLicenseError::MissingNotice {
            path: root.join(name),
        });
    }

    Ok(())
}

fn is_indexed_notice(name: &str) -> bool {
    let Some((_, suffix)) = name.rsplit_once("_LICENSE_") else {
        return false;
    };

    suffix
        .strip_suffix(".txt")
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}

fn open_notices(
    directory: &Dir,
    root: &Path,
    licenses: BTreeMap<String, String>,
) -> Result<Vec<OpenedNotice>, StaticPhpCliLicenseError> {
    licenses
        .into_iter()
        .map(|(artifact, license)| {
            let filename = format!("{artifact}_LICENSE.txt");
            let path = root.join(&filename);
            let (file, snapshot) = open_verified_file(directory, filename.as_ref(), &path)?;
            let metadata = file
                .metadata()
                .map_err(|source| io_error("inspect", &path, source))?;
            if metadata.len() == 0 {
                return Err(StaticPhpCliLicenseError::EmptyNotice { path });
            }
            if metadata.len() > MAX_NOTICE_BYTES {
                return Err(StaticPhpCliLicenseError::NoticeTooLarge { path });
            }

            Ok(OpenedNotice {
                directory: directory
                    .try_clone()
                    .map_err(|source| io_error("clone directory", root, source))?,
                file,
                path,
                snapshot,
                license,
                artifact,
                filename,
            })
        })
        .collect()
}

fn create_destination(root: &Path) -> Result<DestinationGuard, StaticPhpCliLicenseError> {
    let name = root
        .file_name()
        .ok_or_else(|| StaticPhpCliLicenseError::UnsafeProviderPath {
            path: root.to_path_buf(),
        })?;
    let parent_path = root
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = open_directory(parent_path)?;

    match parent.create_dir(name) {
        Ok(()) => {
            let directory = parent
                .open_dir_nofollow(name)
                .map_err(|source| io_error("open", root, source))?;
            let identity = directory_snapshot(&directory, root)?;

            Ok(DestinationGuard {
                directory,
                parent,
                name: name.to_os_string(),
                identity,
                path: root.to_path_buf(),
                remove: true,
            })
        }
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
            Err(StaticPhpCliLicenseError::DestinationExists {
                path: root.to_path_buf(),
            })
        }
        Err(source) => Err(io_error("create", root, source)),
    }
}

fn copy_notices(
    destination: &Dir,
    destination_path: &Path,
    notices: Vec<OpenedNotice>,
) -> Result<Vec<RuntimeLicenseEntry>, StaticPhpCliLicenseError> {
    let mut entries = Vec::with_capacity(notices.len());
    let mut total_bytes = 0_u64;
    for mut notice in notices {
        let path = destination_path.join(&notice.filename);
        let mut options = CapOpenOptions::new();
        options
            .create_new(true)
            .write(true)
            .follow(FollowSymlinks::No);
        let mut output = destination
            .open_with(&notice.filename, &options)
            .map(cap_std::fs::File::into_std)
            .map_err(|source| io_error("create", &path, source))?;
        let mut digest = Sha256::new();
        let mut bytes = 0_u64;
        let mut buffer = [0_u8; 16 * 1024];

        loop {
            let read = notice
                .file
                .read(&mut buffer)
                .map_err(|source| io_error("read", notice.path(), source))?;
            if read == 0 {
                break;
            }
            output
                .write_all(&buffer[..read])
                .map_err(|source| io_error("write", &path, source))?;
            digest.update(&buffer[..read]);
            bytes = bytes
                .checked_add(read as u64)
                .ok_or_else(|| StaticPhpCliLicenseError::NoticeTooLarge { path: path.clone() })?;
            if bytes > MAX_NOTICE_BYTES {
                return Err(StaticPhpCliLicenseError::NoticeTooLarge { path });
            }
        }

        if bytes == 0 {
            return Err(StaticPhpCliLicenseError::EmptyNotice {
                path: notice.path().to_path_buf(),
            });
        }

        output
            .sync_all()
            .map_err(|source| io_error("sync", &path, source))?;
        notice.verify_unchanged()?;

        total_bytes = add_notice_bytes(total_bytes, bytes, MAX_NOTICE_SET_BYTES)?;

        entries.push(
            RuntimeLicenseEntry::new(
                notice.artifact,
                notice.license,
                notice.filename,
                format!("{:x}", digest.finalize()),
            )
            .map_err(|source| {
                StaticPhpCliLicenseError::Manifest(LicenseManifestCreateError::Manifest(source))
            })?,
        );
    }

    Ok(entries)
}

fn add_notice_bytes(total: u64, notice: u64, limit: u64) -> Result<u64, StaticPhpCliLicenseError> {
    let total = total
        .checked_add(notice)
        .ok_or(StaticPhpCliLicenseError::NoticeSetTooLarge { limit })?;
    if total > limit {
        return Err(StaticPhpCliLicenseError::NoticeSetTooLarge { limit });
    }

    Ok(total)
}

fn validate_destination(
    directory: &Dir,
    root: &Path,
    manifest: &RuntimeLicenseManifest,
) -> Result<(), StaticPhpCliLicenseError> {
    let expected = manifest
        .artifacts()
        .iter()
        .map(|entry| entry.notice().as_str().to_owned())
        .collect::<BTreeSet<_>>();
    let observed = directory
        .entries()
        .map_err(|source| io_error("read", root, source))?
        .map(|entry| {
            let entry = entry.map_err(|source| io_error("read", root, source))?;
            entry
                .file_name()
                .into_string()
                .map_err(|name| StaticPhpCliLicenseError::NonUtf8Path {
                    path: root.join(name),
                })
        })
        .collect::<Result<BTreeSet<_>, _>>()?;

    if observed != expected {
        return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
            path: root.to_path_buf(),
        });
    }

    for entry in manifest.artifacts() {
        let notice = entry.notice().as_str();
        let path = root.join(notice);
        let (mut file, snapshot) = open_verified_file(directory, notice.as_ref(), &path)?;
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 16 * 1024];

        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|source| io_error("read", &path, source))?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
        }

        verify_opened_file(directory, notice.as_ref(), &path, &file, &snapshot)?;

        if format!("{:x}", digest.finalize()) != entry.notice_sha256() {
            return Err(StaticPhpCliLicenseError::UnsafeProviderPath { path });
        }
    }

    Ok(())
}

fn open_directory(path: &Path) -> Result<Dir, StaticPhpCliLicenseError> {
    let before = symlink_metadata(path).map_err(|source| io_error("inspect", path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
            path: path.to_path_buf(),
        });
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error("open", path, source))?;
    let opened = directory_snapshot(&directory, path)?;
    let after = symlink_metadata(path).map_err(|source| io_error("inspect", path, source))?;

    if after.file_type().is_symlink()
        || !after.is_dir()
        || !same_file(&before, &after)
        || !same_snapshot(&opened, &snapshot(&after))
    {
        return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
            path: path.to_path_buf(),
        });
    }

    Ok(directory)
}

fn read_verified_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, StaticPhpCliLicenseError> {
    let (mut file, before) = open_verified_file(directory, name, path)?;
    if before.length > max_bytes {
        return Err(StaticPhpCliLicenseError::SummaryTooLarge {
            path: path.to_path_buf(),
            limit: max_bytes,
        });
    }
    let capacity = usize::try_from(before.length).unwrap_or(usize::MAX);
    let mut bytes = Vec::with_capacity(capacity);
    Read::by_ref(&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| io_error("read", path, source))?;
    if bytes.len() as u64 > max_bytes {
        return Err(StaticPhpCliLicenseError::SummaryTooLarge {
            path: path.to_path_buf(),
            limit: max_bytes,
        });
    }
    verify_opened_file(directory, name, path, &file, &before)?;

    Ok(bytes)
}

fn open_verified_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(File, FileSnapshot), StaticPhpCliLicenseError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;
    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
            path: path.to_path_buf(),
        });
    }

    let mut options = CapOpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = directory
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error("open", path, source))?;
    let snapshot = cap_snapshot(&before);

    verify_opened_file(directory, name, path, &file, &snapshot)?;

    Ok((file, snapshot))
}

fn verify_opened_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    expected: &FileSnapshot,
) -> Result<(), StaticPhpCliLicenseError> {
    let opened = file_metadata(file).map_err(|source| io_error("inspect", path, source))?;
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect", path, source))?;

    if !opened.is_file()
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || !same_snapshot(expected, &snapshot(&opened))
        || !same_snapshot(expected, &cap_snapshot(&current))
    {
        return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
            path: path.to_path_buf(),
        });
    }

    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

#[cfg(unix)]
fn file_metadata(file: &File) -> io::Result<Metadata> {
    file.metadata()
}

#[cfg(unix)]
fn snapshot(metadata: &Metadata) -> FileSnapshot {
    use std::os::unix::fs::MetadataExt as _;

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

#[cfg(unix)]
fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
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

fn same_snapshot(left: &FileSnapshot, right: &FileSnapshot) -> bool {
    left == right
}

fn same_identity(left: &FileSnapshot, right: &FileSnapshot) -> bool {
    left.device == right.device && left.inode == right.inode
}

fn directory_snapshot(
    directory: &Dir,
    path: &Path,
) -> Result<FileSnapshot, StaticPhpCliLicenseError> {
    let metadata = directory
        .dir_metadata()
        .map_err(|source| io_error("inspect", path, source))?;

    Ok(cap_snapshot(&metadata))
}

#[cfg(unix)]
fn same_file(left: &Metadata, right: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(windows)]
fn same_file(left: &Metadata, right: &Metadata) -> bool {
    same_identity(&snapshot(left), &snapshot(right))
}

fn sync_directory(directory: &Dir, path: &Path) -> Result<(), StaticPhpCliLicenseError> {
    directory_sync::sync_directory(directory, path).map_err(|error| match error {
        directory_sync::DirectorySyncError::Unsafe { path, .. } => {
            StaticPhpCliLicenseError::UnsafeProviderPath { path }
        }
        directory_sync::DirectorySyncError::Io {
            operation,
            path,
            source,
        } => io_error(operation, &path, source),
    })
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> StaticPhpCliLicenseError {
    StaticPhpCliLicenseError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

struct OpenedNotice {
    directory: Dir,
    file: File,
    path: PathBuf,
    snapshot: FileSnapshot,
    license: String,
    artifact: String,
    filename: String,
}

impl OpenedNotice {
    fn path(&self) -> &Path {
        &self.path
    }

    fn verify_unchanged(&self) -> Result<(), StaticPhpCliLicenseError> {
        let name =
            self.path
                .file_name()
                .ok_or_else(|| StaticPhpCliLicenseError::UnsafeProviderPath {
                    path: self.path.clone(),
                })?;

        verify_opened_file(
            &self.directory,
            name,
            &self.path,
            &self.file,
            &self.snapshot,
        )
    }
}

struct DestinationGuard {
    directory: Dir,
    parent: Dir,
    name: OsString,
    identity: FileSnapshot,
    path: PathBuf,
    remove: bool,
}

impl DestinationGuard {
    fn verify_binding(&self) -> Result<(), StaticPhpCliLicenseError> {
        let current = self
            .parent
            .symlink_metadata(&self.name)
            .map_err(|source| io_error("inspect", &self.path, source))?;

        if current.file_type().is_symlink()
            || !current.is_dir()
            || !same_identity(&self.identity, &cap_snapshot(&current))
            || !same_identity(
                &self.identity,
                &directory_snapshot(&self.directory, &self.path)?,
            )
        {
            return Err(StaticPhpCliLicenseError::UnsafeProviderPath {
                path: self.path.clone(),
            });
        }

        Ok(())
    }

    fn keep(&mut self) {
        self.remove = false;
    }
}

impl Drop for DestinationGuard {
    fn drop(&mut self) {
        if self.remove
            && let Ok(directory) = self.directory.try_clone()
        {
            let _ = directory.remove_open_dir_all();
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderLicenseSummary {
    artifacts: SummaryArtifacts,
    #[serde(rename = "summary")]
    _summary: IgnoredAny,
}

struct SummaryArtifacts(Vec<(String, SummaryArtifact)>);

impl<'de> Deserialize<'de> for SummaryArtifacts {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(SummaryArtifactsVisitor)
    }
}

struct SummaryArtifactsVisitor;

impl<'de> Visitor<'de> for SummaryArtifactsVisitor {
    type Value = SummaryArtifacts;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Static PHP CLI artifact-to-license object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut artifacts =
            Vec::with_capacity(map.size_hint().unwrap_or(0).min(MAX_SUMMARY_ARTIFACTS));
        while let Some(entry) = map.next_entry()? {
            if artifacts.len() == MAX_SUMMARY_ARTIFACTS {
                return Err(A::Error::custom(format_args!(
                    "Static PHP CLI license summary exceeds {MAX_SUMMARY_ARTIFACTS} artifacts"
                )));
            }
            artifacts.push(entry);
        }
        Ok(SummaryArtifacts(artifacts))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryArtifact {
    license: String,
    #[serde(default, rename = "dumped-at")]
    _dumped_at: Option<IgnoredAny>,
}

/// Errors returned when validating or importing a `static-php-cli` license export.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StaticPhpCliLicenseError {
    /// The resolved build lock is invalid.
    #[error("invalid runtime build lock: {0}")]
    BuildLock(#[from] RuntimeBuildLockError),
    /// The runtime profile is invalid.
    #[error("invalid runtime profile: {0}")]
    RuntimeProfile(#[source] RuntimeProfileError),
    /// The canonical build-lock identity could not be produced.
    #[error("could not compute runtime build-lock identity: {0}")]
    BuildLockIdentity(#[from] RuntimeBuildLockJsonError),
    /// The runtime profile records another build lock.
    #[error("runtime profile records build lock {found}; expected {expected}")]
    BuildLockMismatch {
        /// Digest of the supplied build lock.
        expected: String,
        /// Digest recorded by the runtime profile.
        found: String,
    },
    /// Runtime profile provenance does not name the pinned provider and version.
    #[error("runtime profile provider does not match the runtime build lock")]
    ProviderMismatch,
    /// The provider summary is malformed or has unsupported fields.
    #[error("invalid Static PHP CLI license summary {path}: {source}")]
    InvalidSummary {
        /// Rejected summary path.
        path: PathBuf,
        /// JSON decoding failure.
        #[source]
        source: serde_json::Error,
    },
    /// The provider summary exceeds the supported input bound.
    #[error("Static PHP CLI license summary exceeds {limit} bytes: {path}")]
    SummaryTooLarge {
        /// Oversized summary path.
        path: PathBuf,
        /// Maximum accepted byte length.
        limit: u64,
    },
    /// An artifact occurs more than once in the provider summary.
    #[error("duplicate Static PHP CLI license artifact {artifact:?}")]
    DuplicateArtifact {
        /// Duplicated artifact name.
        artifact: String,
    },
    /// A resolved artifact is absent from the provider summary.
    #[error("resolved artifact {artifact:?} has no Static PHP CLI license entry")]
    MissingArtifact {
        /// Missing artifact name.
        artifact: String,
    },
    /// The provider summary names an artifact absent from the build lock.
    #[error("Static PHP CLI license artifact {artifact:?} is absent from the build lock")]
    UnexpectedArtifact {
        /// Unexpected artifact name.
        artifact: String,
    },
    /// An expected provider notice file is absent.
    #[error("missing Static PHP CLI notice {path}")]
    MissingNotice {
        /// Missing notice path.
        path: PathBuf,
    },
    /// A provider license directory contains a stale or unrecognized file.
    #[error("unexpected Static PHP CLI license file {path}")]
    UnexpectedProviderFile {
        /// Unexpected file path.
        path: PathBuf,
    },
    /// Static PHP CLI emitted multiple notice files for one artifact.
    #[error("multiple notice files are unsupported: {path}")]
    MultipleNoticesUnsupported {
        /// Indexed notice path.
        path: PathBuf,
    },
    /// A provider path is a symlink, special file, or changed while opening.
    #[error("unsafe Static PHP CLI license path {path}")]
    UnsafeProviderPath {
        /// Rejected path.
        path: PathBuf,
    },
    /// A provider path is not valid UTF-8.
    #[error("Static PHP CLI license path is not UTF-8: {path:?}")]
    NonUtf8Path {
        /// Rejected path.
        path: PathBuf,
    },
    /// A notice contains no bytes.
    #[error("Static PHP CLI notice is empty: {path}")]
    EmptyNotice {
        /// Empty notice path.
        path: PathBuf,
    },
    /// A notice exceeds the supported input bound.
    #[error("Static PHP CLI notice is too large: {path}")]
    NoticeTooLarge {
        /// Oversized notice path.
        path: PathBuf,
    },
    /// All notices together exceed the supported input bound.
    #[error("Static PHP CLI notices exceed {limit} bytes in total")]
    NoticeSetTooLarge {
        /// Maximum accepted total byte length.
        limit: u64,
    },
    /// The clean destination already exists.
    #[error("runtime notice destination already exists: {path}")]
    DestinationExists {
        /// Existing destination path.
        path: PathBuf,
    },
    /// Manifest construction rejected imported data.
    #[error("invalid imported runtime license manifest: {0}")]
    Manifest(#[source] LicenseManifestCreateError),
    /// The imported manifest does not match the resolved build lock.
    #[error("imported runtime licenses do not match the build lock: {0}")]
    PublicationInputs(#[from] RuntimePublicationInputsError),
    /// The clean notice bundle failed final validation.
    #[error("invalid imported runtime notice bundle: {0}")]
    Bundle(#[source] LicenseBundleError),
    /// A filesystem operation failed.
    #[error("failed to {operation} {path}: {source}")]
    Io {
        /// Operation attempted.
        operation: &'static str,
        /// Affected filesystem path.
        path: PathBuf,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::CString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use cap_std::ambient_authority;
    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn directory_sync_rejects_a_replaced_path() {
        let root = tempdir().unwrap();
        let path = root.path().join("notices");
        fs::create_dir(&path).unwrap();
        let directory = Dir::open_ambient_dir(&path, ambient_authority()).unwrap();
        let displaced = root.path().join("displaced");
        fs::rename(&path, &displaced).unwrap();
        fs::create_dir(&path).unwrap();

        let error = sync_directory(&directory, &path).unwrap_err();

        assert!(matches!(
            error,
            StaticPhpCliLicenseError::UnsafeProviderPath { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn destination_cleanup_removes_the_opened_directory_and_preserves_replacement() {
        let root = tempdir().unwrap();
        let destination = root.path().join("notices");
        let guard = create_destination(&destination).unwrap();
        let displaced = root.path().join("displaced");
        fs::rename(&destination, &displaced).unwrap();
        fs::create_dir(&destination).unwrap();
        let marker = destination.join("marker");
        fs::write(&marker, b"replacement").unwrap();

        drop(guard);

        assert_eq!(fs::read(marker).unwrap(), b"replacement");
        assert!(!displaced.exists());
    }

    #[test]
    fn notice_open_rejects_a_hard_link() {
        let root = tempdir().unwrap();
        let notice = root.path().join("php_LICENSE.txt");
        fs::write(&notice, b"license").unwrap();
        fs::hard_link(&notice, root.path().join("alias")).unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        assert!(matches!(
            open_verified_file(&directory, "php_LICENSE.txt".as_ref(), &notice),
            Err(StaticPhpCliLicenseError::UnsafeProviderPath { .. })
        ));
    }

    #[test]
    fn notice_revalidation_rejects_a_replacement() {
        let root = tempdir().unwrap();
        let notice = root.path().join("php_LICENSE.txt");
        fs::write(&notice, b"original").unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let (file, snapshot) =
            open_verified_file(&directory, "php_LICENSE.txt".as_ref(), &notice).unwrap();
        fs::rename(&notice, root.path().join("displaced")).unwrap();
        fs::write(&notice, b"replacement").unwrap();

        assert!(matches!(
            verify_opened_file(
                &directory,
                "php_LICENSE.txt".as_ref(),
                &notice,
                &file,
                &snapshot,
            ),
            Err(StaticPhpCliLicenseError::UnsafeProviderPath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn notice_revalidation_rejects_a_mode_change() {
        let root = tempdir().unwrap();
        let notice = root.path().join("php_LICENSE.txt");
        fs::write(&notice, b"original").unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let (file, snapshot) =
            open_verified_file(&directory, "php_LICENSE.txt".as_ref(), &notice).unwrap();
        fs::set_permissions(&notice, fs::Permissions::from_mode(0o400)).unwrap();

        assert!(matches!(
            verify_opened_file(
                &directory,
                "php_LICENSE.txt".as_ref(),
                &notice,
                &file,
                &snapshot,
            ),
            Err(StaticPhpCliLicenseError::UnsafeProviderPath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn notice_open_rejects_a_fifo_without_blocking() {
        let root = tempdir().unwrap();
        let notice = root.path().join("php_LICENSE.txt");
        let name = CString::new(notice.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a live, NUL-terminated path and the mode is valid.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        assert!(matches!(
            open_verified_file(&directory, "php_LICENSE.txt".as_ref(), &notice),
            Err(StaticPhpCliLicenseError::UnsafeProviderPath { .. })
        ));
    }

    #[test]
    fn summary_reader_rejects_more_bytes_than_the_limit() {
        let root = tempdir().unwrap();
        let path = root.path().join(SUMMARY_FILE);
        fs::write(&path, b"12345").unwrap();
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        assert!(matches!(
            read_verified_file(&directory, SUMMARY_FILE.as_ref(), &path, 4),
            Err(StaticPhpCliLicenseError::SummaryTooLarge { limit: 4, .. })
        ));
    }

    #[test]
    fn summary_parser_rejects_more_artifacts_than_the_limit() {
        let artifacts = (0..=MAX_SUMMARY_ARTIFACTS)
            .map(|index| format!(r#""artifact-{index}":{{"license":"test"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let summary = format!(r#"{{"artifacts":{{{artifacts}}},"summary":{{}}}}"#);

        assert!(serde_json::from_str::<ProviderLicenseSummary>(&summary).is_err());
    }

    #[test]
    fn notice_total_rejects_overflow_and_excess() {
        assert!(matches!(
            add_notice_bytes(u64::MAX, 1, u64::MAX),
            Err(StaticPhpCliLicenseError::NoticeSetTooLarge { .. })
        ));
        assert!(matches!(
            add_notice_bytes(4, 1, 4),
            Err(StaticPhpCliLicenseError::NoticeSetTooLarge { limit: 4 })
        ));
    }
}
