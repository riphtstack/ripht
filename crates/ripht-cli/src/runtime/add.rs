use std::collections::BTreeSet;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{self, Component, Path, PathBuf};

use flate2::read::MultiGzDecoder;
use ripht::PhpBuild;
use ripht::advanced::build::{RuntimeAssemblyError, RuntimePublicationOutcome};
use ripht::build::BuildName;
use ripht::build::BuildTree;
use tempfile::TempDir;

use super::{Session, StoreError};
use crate::host_commands::bundle_problem;
use crate::problem::{Problem, Source};

impl Session {
    pub(crate) fn add(&self, source: &Path, worker: Option<&Path>) -> Result<(), Box<dyn Error>> {
        if let Some(worker) = worker {
            let tree = BuildTree::from_prefix_artifact(source, worker, &std::env::temp_dir())
                .map_err(|error| {
                    self.problem(Some("inputs"), staged_build_problem(source, &error))
                })?;
            let (outcome, name) = self.publish(tree.path(), None)?;
            return self.render_publication(&outcome, &name);
        }
        let (outcome, name) = if source.is_dir() {
            self.publish(&runtime_directory(source), None)?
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
    ) -> Result<(RuntimePublicationOutcome, BuildName), Box<dyn Error>> {
        let archive_error = |error| self.archive_error(source, error);
        let scratch = TempDir::new().map_err(archive_error)?;
        extract_runtime(archive, scratch.path()).map_err(archive_error)?;
        self.publish(
            &archive_runtime(scratch.path()).map_err(archive_error)?,
            version,
        )
    }

    fn archive_error(&self, path: &Path, error: io::Error) -> Box<dyn Error> {
        let code = "runtime_load_failed";
        let message = format!("Ripht couldn't open '{}' as a PHP build.", path.display());
        let problem = if error.kind() == io::ErrorKind::InvalidData {
            Problem::reported(code, message).debug(error)
        } else {
            Problem::io(code, message, &error)
        };
        self.problem(Some("inputs"), problem)
    }

    pub(super) fn publish(
        &self,
        source: &Path,
        version: Option<&str>,
    ) -> Result<(RuntimePublicationOutcome, BuildName), Box<dyn Error>> {
        let bundle = PhpBuild::open(source).map_err(|error| {
            self.problem(None, bundle_problem(&error).with_code("runtime_invalid"))
        })?;
        let actual = bundle.metadata().php_version();
        if let Some(expected) = version
            && expected != actual
        {
            return Err(self.error(
                "download_php_mismatch",
                Some("inputs"),
                format!("Ripht expected PHP {expected}, but the download contains PHP {actual}."),
            ));
        }
        let name = self.parse_name(actual)?;
        let outcome = self
            .store
            .install(source, None)
            .map_err(|error| self.fail(&error))?;
        match self.store.name_build(&name, &outcome.build_id) {
            Ok(()) => {}
            Err(StoreError::BuildNameTaken { .. }) => {
                super::replace_older_build(&self.store, &name, &outcome.build_id)
                    .map_err(|error| self.fail(&error))?;
            }
            Err(error) => return Err(self.fail(&error)),
        }
        Ok((outcome, name))
    }
}

fn staged_build_problem(artifact: &Path, error: &RuntimeAssemblyError) -> Problem {
    let RuntimeAssemblyError::WorkerProbe { source, .. } = error else {
        return Problem::from_library(error).expect("registered PHP build error");
    };
    let problem = Problem::reported(
        error.code(),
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

fn runtime_directory(root: &Path) -> PathBuf {
    if root.join("ripht-runtime.json").is_file() {
        root.to_path_buf()
    } else {
        root.join("runtime")
    }
}

fn archive_runtime(root: &Path) -> io::Result<PathBuf> {
    let direct = runtime_directory(root);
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
    Ok(runtime_directory(&entry.path()))
}

fn extract_runtime(archive: File, destination: &Path) -> io::Result<()> {
    let mut input = BufReader::new(archive);
    if input.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        unpack(
            MultiGzDecoder::new(input),
            destination,
            ArchiveKind::Runtime,
        )
    } else {
        unpack(input, destination, ArchiveKind::Runtime)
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
    Runtime,
    Source,
}

fn unpack(read: impl Read, destination: &Path, archive_kind: ArchiveKind) -> io::Result<()> {
    const MAX_ENTRIES: usize = 32_768;
    const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    let mut paths = BTreeSet::new();
    let mut bytes = 0u64;
    let mut archive = tar::Archive::new(read);
    archive.set_mask(0o7022);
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
        if matches!(archive_kind, ArchiveKind::Runtime)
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
            entry.unpack(output)?;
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

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
