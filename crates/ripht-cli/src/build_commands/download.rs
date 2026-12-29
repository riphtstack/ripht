//! Downloading official PHP builds and Ripht source tarballs from Ripht's
//! GitHub releases on macOS and Linux (arm64 and x86_64, glibc on Linux).
//!
//! When a requested PHP version matches the bundled build shipped beside the
//! running `ripht` executable, installs that local build instead of hitting the
//! network. Otherwise downloads and SHA-256 verifies the matching release
//! archive through [`crate::release::Release`].

use std::error::Error;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::Path;

use ripht::advanced::build::PhpRelease;
use serde::Serialize;

use super::Session;
use crate::problem::{CliProblemCode, Problem, ProblemPhase, Source};
use crate::release::{RELEASE_TAG, Release, ReleaseSettings, RequestedPhp};
use crate::unusable_build::use_here;

/// Where downloads stay in Ripht's home, in one directory for each release.
const RELEASES: &str = "cache/releases";
const ARCHIVE_PREFIX: &str = concat!("ripht-", env!("CARGO_PKG_VERSION"), "-php");
const SOURCE_ARCHIVE: &str = concat!("ripht-", env!("CARGO_PKG_VERSION"), "-source.tar.gz");

impl Session {
    pub(super) fn install_requested_php(&self, name: &str) -> Result<bool, Box<dyn Error>> {
        let Some(requested) = RequestedPhp::parse(name) else {
            return Ok(false);
        };
        let linked = ripht::execution::PHP_VERSION;
        if PhpRelease::parse(linked).is_some_and(|release| requested.matches(release)) {
            let executable = std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .map_err(|error| {
                    self.problem(
                        Some(ProblemPhase::Inputs),
                        Problem::io(
                            CliProblemCode::PhpExecutableMissing,
                            "Ripht couldn't find its running executable.",
                            &error,
                        ),
                    )
                })?;
            let bundled_error =
                |error: Box<Problem>| self.problem(Some(ProblemPhase::Inputs), *error);
            if let Some(runtime) = crate::bundled::locate(&executable).map_err(bundled_error)? {
                crate::bundled::verify(&executable, &runtime).map_err(bundled_error)?;
                self.publish(&runtime, Some(linked))?;
                return Ok(true);
            }
        }
        let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => "macos-arm64",
            ("macos", "x86_64") => "macos-x86_64",
            ("linux", "x86_64") if cfg!(target_env = "gnu") => "linux-glibc-x86_64",
            ("linux", "aarch64") if cfg!(target_env = "gnu") => "linux-glibc-arm64",
            _ => return Err(self.error(
                CliProblemCode::UnsupportedPlatform,
                Some(ProblemPhase::Download),
                "Ripht's PHP downloads are available for macOS and for Linux with glibc, on arm64 and x86_64."
                    .to_owned(),
            )),
        };
        let fail = |error: io::Error| {
            let code = CliProblemCode::PhpDownloadFailed;
            let what = format!("Ripht couldn't download PHP {name}.");
            let explained = error.kind() == io::ErrorKind::InvalidData
                || error.kind() == io::ErrorKind::NotFound && error.raw_os_error().is_none();
            let problem = if explained {
                Problem::reported(code, format!("{what} {error}"))
            } else {
                Problem::reported(code, what).external(Source::Os, error)
            };
            self.problem(Some(ProblemPhase::Download), problem)
        };
        let home = crate::locations::ripht_home()
            .and_then(|home| {
                home.ok_or_else(|| io::Error::other("Set RIPHT_HOME to a writable directory."))
            })
            .map_err(fail)?;
        let settings = ReleaseSettings::read(&home).map_err(fail)?;
        if !self.json {
            let _ = writeln!(
                io::stderr().lock(),
                "Looking for PHP {name} in Ripht {RELEASE_TAG}…"
            );
        }
        let release = Release::fetch(&settings).map_err(fail)?;
        let suffix = format!("-{platform}.tar.gz");
        let Some((version, file)) = release.php_file(requested, ARCHIVE_PREFIX, &suffix) else {
            let branch = requested.branch();
            let problem = Problem::reported(
                CliProblemCode::PhpDownloadUnavailable,
                format!("Ripht {RELEASE_TAG} has no PHP {name} download for this computer."),
            );
            let other = release
                .php_file(RequestedPhp::Branch(&branch), ARCHIVE_PREFIX, &suffix)
                .filter(|_| branch != name);
            let problem = match other {
                Some((version, _)) => {
                    let command = match &self.config {
                        Some(config) => use_here(config, &branch),
                        None => ["ripht", "use", &branch, "--global"]
                            .map(str::to_owned)
                            .to_vec(),
                    };
                    problem
                        .advice(format!("It has PHP {version}."))
                        .next(command)
                }
                None => problem,
            };
            return Err(self.problem(Some(ProblemPhase::Download), problem));
        };
        let cache = home.join(RELEASES).join(RELEASE_TAG);
        let archive = release
            .verified_archive(
                &cache,
                file,
                (!self.json).then_some("Downloading the PHP build…"),
            )
            .map_err(fail)?;
        self.publish_archive(&cache.join(file), archive, Some(version))?;
        Ok(true)
    }
}

/// What another Ripht version downloaded.
#[derive(Serialize)]
pub(super) struct OldDownloads {
    release: String,
    bytes: u64,
    /// Why they are still there.
    error: Option<String>,
}

impl OldDownloads {
    pub(super) fn text(&self, dry_run: bool) -> String {
        let megabytes = self.bytes as f64 / 1_000_000.0;
        let what = format!(
            "the downloads of Ripht {} ({megabytes:.1} MB)",
            self.release
        );
        match &self.error {
            Some(error) => format!("kept {what}: {error}"),
            None if dry_run => format!("would remove {what}"),
            None => format!("removed {what}"),
        }
    }
}

/// Removes what other Ripht versions downloaded, except where one is downloading now.
pub(super) fn clean_downloads(home: &Path, dry_run: bool) -> io::Result<Vec<OldDownloads>> {
    let releases = match fs::read_dir(home.join(RELEASES)) {
        Ok(releases) => releases,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut cleaned = Vec::new();
    for entry in releases {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || entry.file_name() == RELEASE_TAG {
            continue;
        }
        let directory = File::open(entry.path())?;
        if matches!(directory.try_lock(), Err(TryLockError::WouldBlock)) {
            continue;
        }
        let mut bytes = 0;
        for file in fs::read_dir(entry.path())? {
            bytes += file?.metadata()?.len();
        }
        let removed = if dry_run {
            Ok(())
        } else {
            fs::remove_dir_all(entry.path())
        };
        cleaned.push(OldDownloads {
            release: entry.file_name().to_string_lossy().into_owned(),
            bytes,
            error: removed.err().map(|error| error.to_string()),
        });
    }
    cleaned.sort_by(|one, other| one.release.cmp(&other.release));
    Ok(cleaned)
}

pub(super) fn source_archive(home: &Path, announce: bool) -> io::Result<File> {
    Release::fetch(&ReleaseSettings::read(home)?)?.verified_archive(
        &home.join(RELEASES).join(RELEASE_TAG),
        SOURCE_ARCHIVE,
        announce.then_some("Downloading the Rust source for this version of Ripht…"),
    )
}
