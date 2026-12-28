//! Downloading official PHP builds and Ripht source tarballs from Ripht's
//! GitHub releases on macOS and Linux (arm64 and x86_64, glibc on Linux).
//!
//! When a requested PHP version matches the bundled build shipped beside the
//! running `ripht` executable, installs that local build instead of hitting the
//! network. Otherwise downloads and SHA-256 verifies the matching release
//! archive through [`crate::release::Release`].

use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use crate::problem::CliProblemCode;

use ripht::advanced::build::PhpRelease;

use super::Session;
use crate::release::{RELEASE_TAG, Release, ReleaseSettings, RequestedPhp};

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
                        Some(crate::problem::ProblemPhase::Inputs),
                        crate::problem::Problem::io(
                            CliProblemCode::PhpExecutableMissing,
                            "Ripht couldn't find its running executable.",
                            &error,
                        ),
                    )
                })?;
            let bundled_error = |error: Box<crate::problem::Problem>| {
                self.problem(Some(crate::problem::ProblemPhase::Inputs), *error)
            };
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
                Some(crate::problem::ProblemPhase::Download),
                "Ripht's PHP downloads are available for macOS and for Linux with glibc, on arm64 and x86_64."
                    .to_owned(),
            )),
        };
        let fail = |error: io::Error| {
            use crate::problem::{Problem, ProblemCode, Source};
            let code = "php_download_failed";
            let what = format!("Ripht couldn't download PHP {name}.");
            let problem = match error.kind() {
                io::ErrorKind::InvalidData => {
                    Problem::reported(ProblemCode::Library(code), format!("{what} {error}"))
                }
                io::ErrorKind::NotFound if error.raw_os_error().is_none() => {
                    Problem::reported(ProblemCode::Library(code), format!("{what} {error}"))
                }
                _ => {
                    Problem::reported(ProblemCode::Library(code), what).external(Source::Os, error)
                }
            };
            self.problem(Some(crate::problem::ProblemPhase::Download), problem)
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
        let Some((version, file)) =
            release.php_file(requested, ARCHIVE_PREFIX, &format!("-{platform}.tar.gz"))
        else {
            return Err(self.error(
                CliProblemCode::PhpDownloadUnavailable,
                Some(crate::problem::ProblemPhase::Download),
                format!("Ripht {RELEASE_TAG} has no PHP {name} download for this computer."),
            ));
        };
        let cache = home.join("cache/releases").join(RELEASE_TAG);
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

pub(super) fn source_archive(home: &Path, announce: bool) -> io::Result<File> {
    Release::fetch(&ReleaseSettings::read(home)?)?.verified_archive(
        &home.join("cache/releases").join(RELEASE_TAG),
        SOURCE_ARCHIVE,
        announce.then_some("Downloading the Rust source for this version of Ripht…"),
    )
}
