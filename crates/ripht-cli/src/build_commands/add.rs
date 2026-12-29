//! Installing local PHP builds (`ripht add`) and extracting verified tar
//! archives for release PHP builds and Ripht source downloads.
//!
//! Supports installing from a build directory, a `.tar` / `.tar.gz` archive,
//! or a staged PHP prefix paired with `--ripht <WORKER>`. Enforces extraction
//! entry count, byte size, path traversal, duplicate path, and file mode
//! limits when unpacking tarballs.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{self, Component, Path, PathBuf};

use flate2::read::MultiGzDecoder;
use ripht::PhpBuild;
use ripht::advanced::build::{BuildPublicationOutcome, BuildTreeError};
use ripht::build::BuildName;
use ripht::build::BuildTree;
use tempfile::TempDir;

use super::Session;
use crate::bundled::{StoreError, install_named};
use crate::host::php_build_problem;
use crate::made_by::MadeBy;
use crate::problem::{CliProblemCode, Problem, ProblemCode, Source};
use crate::unusable_build::UnusableBuild;

impl Session {
    pub(crate) fn add(&self, source: &Path, worker: Option<&Path>) -> Result<(), Box<dyn Error>> {
        if let Some(worker) = worker {
            let tree = BuildTree::from_prefix_artifact(source, worker, &std::env::temp_dir())
                .map_err(|error| {
                    self.problem(
                        Some(crate::problem::ProblemPhase::Inputs),
                        staged_build_problem(source, &error),
                    )
                })?;
            let (outcome, name) = self.publish(tree.path(), None)?;
            return self.render_publication(&outcome, &name);
        }
        let (outcome, name) = if source.is_dir() {
            self.publish(&build_directory(source), None)?
        } else {
            let archive = File::open(source).map_err(|error| self.archive_error(source, error))?;
            self.publish_archive(source, archive, None)?
        };
        self.render_publication(&outcome, &name)
    }

    pub(super) fn publish_archive(
        &self,
        source: &Path,
        archive: File,
        version: Option<&str>,
    ) -> Result<(BuildPublicationOutcome, BuildName), Box<dyn Error>> {
        let archive_error = |error| self.archive_error(source, error);
        let scratch = TempDir::new().map_err(archive_error)?;
        extract_build_archive(archive, scratch.path()).map_err(archive_error)?;
        self.publish(
            &archive_build_directory(scratch.path()).map_err(archive_error)?,
            version,
        )
    }

    fn archive_error(&self, path: &Path, error: io::Error) -> Box<dyn Error> {
        let code = crate::problem::CliProblemCode::BuildLoadFailed.as_str();
        let message = format!("Ripht could not open '{}' as a PHP build", path.display());
        let problem = if error.kind() == io::ErrorKind::InvalidData {
            Problem::reported(ProblemCode::Library(code), format!("{message}: {error}."))
        } else {
            Problem::io(ProblemCode::Library(code), format!("{message}."), &error)
        };
        self.problem(Some(crate::problem::ProblemPhase::Inputs), problem)
    }

    pub(super) fn publish(
        &self,
        source: &Path,
        version: Option<&str>,
    ) -> Result<(BuildPublicationOutcome, BuildName), Box<dyn Error>> {
        match MadeBy::read(source) {
            Ok(MadeBy::Older { php_version }) => {
                let problem = Problem::older_build(&php_version);
                return Err(self.problem(None, problem.advice("Build it again with this Ripht.")));
            }
            Ok(MadeBy::Newer { php_version }) => {
                return Err(self.problem(None, Problem::newer_build(&php_version)));
            }
            Ok(MadeBy::Same) | Err(_) => {}
        }
        let bundle = PhpBuild::open(source).map_err(|error| {
            self.problem(
                None,
                php_build_problem(&error).with_code(CliProblemCode::BuildInvalid),
            )
        })?;
        let actual = bundle.metadata().php_version();
        if let Some(expected) = version
            && expected != actual
        {
            return Err(self.error(
                CliProblemCode::DownloadPhpMismatch,
                Some(crate::problem::ProblemPhase::Inputs),
                format!("Ripht expected PHP {expected}, but the download contains PHP {actual}."),
            ));
        }
        let name = self.parse_name(actual)?;
        let outcome = install_named(self.store_to_change(), source, &name).map_err(|error| {
            match self.lease_usable(&name) {
                Err(unusable @ UnusableBuild::Damaged(_))
                    if matches!(*error, StoreError::BuildNameTaken { .. }) =>
                {
                    self.unusable(&name, unusable)
                }
                _ => self.fail(&error),
            }
        })?;
        Ok((outcome, name))
    }
}

fn staged_build_problem(artifact: &Path, error: &BuildTreeError) -> Problem {
    let BuildTreeError::WorkerProbe { source, .. } = error else {
        return Problem::from_library(error).expect("registered PHP build error");
    };
    let problem = Problem::reported(
        ProblemCode::Library(error.code()),
        "The Ripht executable failed the staged PHP check. From the Ripht source checkout, build against the staged PHP prefix and retry with --ripht pointing to the new executable.",
    )
    .external(Source::Ripht, source);
    let Ok(prefix) = path::absolute(artifact.join("php")) else {
        return problem;
    };
    let Some(prefix) = prefix.to_str() else {
        return problem;
    };
    problem.next([
        "env",
        &format!("RIPHT_PHP_SAPI_PREFIX={prefix}"),
        "cargo",
        "build",
        "--locked",
        "--release",
        "-p",
        "ripht-cli",
        "--bin",
        "ripht",
    ])
}

fn build_directory(root: &Path) -> PathBuf {
    if root.join("ripht-runtime.json").is_file() {
        root.to_path_buf()
    } else {
        root.join("runtime")
    }
}

fn archive_build_directory(root: &Path) -> io::Result<PathBuf> {
    let direct = build_directory(root);
    if direct.join("ripht-runtime.json").is_file() {
        return Ok(direct);
    }
    let mut children = fs::read_dir(root)?;
    let entry = children
        .next()
        .transpose()?
        .ok_or_else(|| invalid("the archive is empty"))?;
    if !entry.file_type()?.is_dir() || children.next().transpose()?.is_some() {
        return Err(invalid("the archive does not contain one PHP build"));
    }
    Ok(build_directory(&entry.path()))
}

fn extract_build_archive(archive: File, destination: &Path) -> io::Result<()> {
    let mut input = BufReader::new(archive);
    if input.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        unpack(
            MultiGzDecoder::new(input),
            destination,
            ArchiveKind::PhpBuild,
        )
    } else {
        unpack(input, destination, ArchiveKind::PhpBuild)
    }
}

pub(super) fn extract_release_source(archive: File, destination: &Path) -> io::Result<PathBuf> {
    unpack(
        MultiGzDecoder::new(archive),
        destination,
        ArchiveKind::Source,
    )?;
    let root = destination.join(RELEASE_SOURCE_ROOT);
    if !root.join("Cargo.toml").is_file() {
        return Err(invalid("the source archive has no Cargo.toml"));
    }
    Ok(root)
}

const RELEASE_SOURCE_ROOT: &str = concat!("ripht-", env!("CARGO_PKG_VERSION"));

enum ArchiveKind {
    PhpBuild,
    Source,
}

fn unpack(read: impl Read, destination: &Path, archive_kind: ArchiveKind) -> io::Result<()> {
    const MAX_ENTRIES: usize = 32_768;
    const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    let mut paths = BTreeSet::new();
    let mut bytes = 0u64;
    let mut archive = tar::Archive::new(read);
    let mut long_name = None;
    for (index, entry) in archive.entries()?.raw(true).enumerate() {
        let mut entry = entry?;
        let size = entry.size();
        bytes = bytes.saturating_add(size);
        if index >= MAX_ENTRIES || bytes > MAX_BYTES || size > MAX_BYTES / 4 {
            return Err(invalid("the archive exceeds the extraction limits"));
        }
        let kind = entry.header().entry_type();
        // git archive records the commit in a global PAX header.
        if matches!(archive_kind, ArchiveKind::Source) && kind.is_pax_global_extensions() {
            if index != 0 || size > 4096 {
                return Err(invalid("the source archive contains invalid Git metadata"));
            }
            continue;
        }
        if kind.is_gnu_longname() {
            if size > 4096 || long_name.is_some() {
                return Err(invalid("the archive contains an invalid long path"));
            }
            let mut path = String::new();
            entry.read_to_string(&mut path)?;
            let path = path
                .strip_suffix('\0')
                .ok_or_else(|| invalid("the archive contains an invalid long path"))?;
            long_name = Some(PathBuf::from(path));
            continue;
        }
        let path = match long_name.take() {
            Some(path) => path,
            None => entry.path()?.into_owned(),
        };
        let path = path.strip_prefix(".").unwrap_or(&path);
        if path
            .components()
            .any(|segment| !matches!(segment, Component::Normal(_)))
            || path.components().count() > 129
        {
            return Err(invalid("the archive contains an invalid path"));
        }
        if matches!(archive_kind, ArchiveKind::Source) && !path.starts_with(RELEASE_SOURCE_ROOT) {
            return Err(invalid(
                "the source archive has an unexpected top-level directory",
            ));
        }
        if path.as_os_str().is_empty() && kind.is_dir() {
            continue;
        }
        // Release tarballs include a convenience link outside the PHP tree.
        if matches!(archive_kind, ArchiveKind::PhpBuild)
            && kind.is_symlink()
            && path.ends_with("bin/php")
            && path.components().count() <= 3
        {
            continue;
        }
        if path.as_os_str().is_empty() || (!kind.is_file() && !kind.is_dir()) {
            return Err(invalid("the archive contains an unsupported entry"));
        }
        let path: PathBuf = path.components().collect();
        let key = path
            .to_str()
            .ok_or_else(|| invalid("an archive path is not UTF-8"))?;
        if !paths.insert(key.to_ascii_lowercase()) {
            return Err(invalid("the archive contains a duplicate path"));
        }
        let output = destination.join(path);
        if kind.is_dir() {
            fs::create_dir_all(output)?;
        } else {
            fs::create_dir_all(
                output
                    .parent()
                    .expect("an archive file is below the extraction root"),
            )?;
            write_file(&mut entry, &output)?;
        }
    }
    if long_name.is_some() {
        return Err(invalid("the archive ends before its last file"));
    }
    if io::copy(&mut archive.into_inner().take(1024 * 1024), &mut io::sink())? == 1024 * 1024 {
        return Err(invalid(
            "the archive has too much data after its last entry",
        ));
    }
    Ok(())
}

/// Writes a regular file entry by hand: `Entry::unpack` reads the raw header
/// name, which a GNU long name cuts short, and takes a name cut at a `/` for a
/// directory.
fn write_file(entry: &mut tar::Entry<impl Read>, output: &Path) -> io::Result<()> {
    let size = entry.size();
    let mode = entry.header().mode()?;
    let mut file = File::create_new(output)?;
    if io::copy(entry, &mut file)? != size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the archive ends inside a file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode & 0o755))?;
    }
    #[cfg(windows)]
    if mode & 0o200 == 0 {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions)?;
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GNU archive whose long file name, cut to the 100-byte header field,
    /// ends at a `/`.
    fn archive_with_a_long_name_cut_at_a_slash(path: &str, contents: &[u8]) -> Vec<u8> {
        assert_eq!(path.as_bytes()[99], b'/');
        archive_with_file(path, 0o644, contents)
    }

    fn archive_with_file(path: &str, mode: u32, contents: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(mode);
        header.set_size(contents.len() as u64);
        builder
            .append_data(&mut header, path, contents)
            .expect("archived file");
        builder.into_inner().expect("archive")
    }

    #[test]
    fn a_long_file_name_cut_at_a_slash_is_still_a_file() {
        let path = format!("{}/mbfl_string.h", "a".repeat(99));
        let archive = archive_with_a_long_name_cut_at_a_slash(&path, b"header");
        let destination = TempDir::new().expect("destination");

        unpack(
            archive.as_slice(),
            destination.path(),
            ArchiveKind::PhpBuild,
        )
        .expect("unpacked");

        let file = destination.path().join(&path);
        assert!(file.is_file(), "{} is not a file", file.display());
        assert_eq!(fs::read(&file).expect("file contents"), b"header");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode();
            assert_eq!(mode(&file) & 0o7777, 0o644);
            assert_eq!(mode(file.parent().expect("parent")) & 0o111, 0o111);
        }
    }

    /// One entry whose name is written as it is, where `tar::Builder` refuses `..`.
    fn entry(kind: tar::EntryType, name: &str, contents: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(contents.len() as u64);
        header.set_cksum();
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(contents);
        bytes.resize(bytes.len().next_multiple_of(512), 0);
        bytes
    }

    #[test]
    fn an_archive_only_writes_new_files_below_its_destination() {
        let file = |name| entry(tar::EntryType::Regular, name, b"escaped");
        let link = entry(tar::EntryType::Symlink, "build/link", b"");
        for (entries, reason) in [
            (file("../escaped"), "the archive contains an invalid path"),
            (
                file("build/../../escaped"),
                "the archive contains an invalid path",
            ),
            (file("/escaped"), "the archive contains an invalid path"),
            (
                [file("build/file"), file("build/FILE")].concat(),
                "the archive contains a duplicate path",
            ),
            (link, "the archive contains an unsupported entry"),
        ] {
            let root = TempDir::new().expect("directory");
            let destination = root.path().join("destination");
            fs::create_dir(&destination).expect("destination");

            let error = unpack(entries.as_slice(), &destination, ArchiveKind::PhpBuild)
                .expect_err("the entry is refused");

            assert_eq!(error.to_string(), reason);
            assert_eq!(fs::read_dir(root.path()).expect("directory").count(), 1);
        }
    }

    #[test]
    fn a_file_cut_short_is_refused() {
        let mut archive = archive_with_file("build/file", 0o644, &[7; 1024]);
        // Drop the file's second data block and both end blocks.
        archive.truncate(512 + 512);
        let destination = TempDir::new().expect("destination");

        let error = unpack(
            archive.as_slice(),
            destination.path(),
            ArchiveKind::PhpBuild,
        )
        .expect_err("a short file is refused");

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_keeps_only_its_owner_bits_and_read_and_execute_for_others() {
        use std::os::unix::fs::PermissionsExt;
        let archive = archive_with_file("build/tool", 0o6777, b"tool");
        let destination = TempDir::new().expect("destination");

        unpack(
            archive.as_slice(),
            destination.path(),
            ArchiveKind::PhpBuild,
        )
        .expect("unpacked");

        let mode = fs::metadata(destination.path().join("build/tool"))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_without_an_owner_write_bit_is_read_only() {
        let archive = archive_with_file("build/notice", 0o444, b"notice");
        let destination = TempDir::new().expect("destination");

        unpack(
            archive.as_slice(),
            destination.path(),
            ArchiveKind::PhpBuild,
        )
        .expect("unpacked");

        let permissions = fs::metadata(destination.path().join("build/notice"))
            .expect("metadata")
            .permissions();
        assert!(permissions.readonly());
    }
}
