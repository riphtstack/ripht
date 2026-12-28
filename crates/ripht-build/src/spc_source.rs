//! Verifying and snapshotting a pinned `static-php-cli` Git checkout.
//!
//! To compile PHP with custom extensions, check out
//! [`static-php-cli`](https://github.com/crazywhalecc/static-php-cli) at the
//! commit returned by [`source_commit`](crate::static_php_cli::source_commit) and run
//! `composer install --no-dev` inside it. [`StaticPhpCliSource::prepare`]
//! verifies that `HEAD` matches the pinned commit, confirms the `git archive`
//! SHA-256, checks `vendor/composer/installed.json` against `composer.lock`,
//! and copies a clean snapshot into the build workspace.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use processkit::{
    Command, JobRunner, OutputBufferPolicy, OverflowMode, ProcessResult, ProcessRunner,
};
use ripht_runtime_manifest::{LicenseManifestError, ProviderPin};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::static_php_cli::{HostTargetError, execution_target};
use crate::tree_identity::{TreeIdentityError, TreeLimits, copy_tree};

const SOURCE_SHA256: &str = "18c953328f77e63813ac02147f851057079fa54febb0bdfcb65e4c136da6b3c1";
const GIT_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const METADATA_LIMIT: u64 = 4 * 1024 * 1024;
const VENDOR_LIMITS: TreeLimits = TreeLimits {
    max_entries: 50_000,
    max_depth: 32,
    max_file_bytes: 32 * 1024 * 1024,
    max_total_bytes: 128 * 1024 * 1024,
};

/// Returns the 40-character Git commit of `static-php-cli` pinned by this
/// Ripht release (stored in `crates/ripht-build/src/spc-sha`).
///
/// # Example
///
/// ```rust
/// use ripht_build::static_php_cli::source_commit;
///
/// let commit = source_commit();
/// assert_eq!(commit.len(), 40);
/// assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()));
/// ```
pub fn static_php_cli_source_commit() -> &'static str {
    include_str!("spc-sha").trim()
}

/// A verified `static-php-cli` source snapshot with locked Composer
/// dependencies, ready for [`SourceBuild`](crate::static_php_cli::SourceBuild).
pub struct StaticPhpCliSource {
    directory: PathBuf,
    lock_sha256: String,
}

impl StaticPhpCliSource {
    /// Verifies the pinned `static-php-cli` checkout and exports a clean
    /// snapshot into `workspace/spc-source`.
    ///
    /// Pass either the checkout directory itself or its `bin/spc` path in
    /// `input`. Checks `HEAD`, the `git archive` SHA-256, and that
    /// `vendor/composer/installed.json` matches `composer.lock`.
    pub async fn prepare(input: &Path, workspace: &Path) -> Result<Self, StaticPhpCliSourceError> {
        let path = input
            .canonicalize()
            .map_err(|_| StaticPhpCliSourceError::Checkout(input.to_path_buf()))?;
        let checkout = if path.is_dir() {
            path.as_path()
        } else if path.ends_with("bin/spc") {
            path.parent()
                .and_then(Path::parent)
                .expect("bin/spc has a root")
        } else {
            return Err(StaticPhpCliSourceError::Checkout(path));
        };
        if !checkout.join(".git").exists() {
            return Err(StaticPhpCliSourceError::Checkout(checkout.to_path_buf()));
        }
        let commit = git_output(checkout, &["rev-parse", "--verify", "HEAD^{commit}"]).await?;
        let found = String::from_utf8_lossy(&commit);
        if found.trim() != static_php_cli_source_commit() {
            return Err(StaticPhpCliSourceError::Commit(found.trim().to_owned()));
        }
        let archive = git_output(
            checkout,
            &[
                "-c",
                "tar.umask=0002",
                "archive",
                "--format=tar",
                static_php_cli_source_commit(),
            ],
        )
        .await?;
        if hex_digest(&archive) != SOURCE_SHA256 {
            return Err(StaticPhpCliSourceError::Digest);
        }

        let directory = workspace.canonicalize()?.join("spc-source");
        fs::create_dir(&directory)?;
        tar::Archive::new(Cursor::new(archive)).unpack(&directory)?;
        let vendor = checkout.join("vendor");
        let export_vendor = directory.join("vendor");
        let lock = bounded_read(&directory.join("composer.lock"))?;
        ensure_vendor(&lock, &vendor, checkout)?;
        fs::create_dir(&export_vendor)?;
        copy_tree(&vendor, &export_vendor, &VENDOR_LIMITS)?;
        ensure_vendor(&lock, &export_vendor, checkout)?;

        Ok(Self {
            directory,
            lock_sha256: hex_digest(&lock),
        })
    }

    /// Returns the exported `static-php-cli` source directory inside the
    /// workspace.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Builds a [`ProviderPin`] recording the reported `static-php-cli`
    /// version, pinned Git commit, `composer.lock` SHA-256, and source archive
    /// digest.
    pub fn provider_pin(&self, version: &str) -> Result<ProviderPin, StaticPhpCliSourceError> {
        Ok(ProviderPin::new(
            "static-php-cli",
            format!(
                "{version}+source.{}.composer-lock.{}",
                static_php_cli_source_commit(),
                self.lock_sha256
            ),
            execution_target()?,
            SOURCE_SHA256,
        )?)
    }
}

/// Runs Git on the repository in `checkout` itself, never on one around it.
async fn git_output(
    checkout: &Path,
    arguments: &[&str],
) -> Result<Vec<u8>, StaticPhpCliSourceError> {
    let command = Command::new("git")
        .current_dir(checkout)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env(
            "GIT_CEILING_DIRECTORIES",
            checkout.parent().unwrap_or(checkout),
        )
        .env("LC_ALL", "C")
        .args(arguments)
        .timeout(Duration::from_secs(3))
        .output_buffer(
            OutputBufferPolicy::unbounded()
                .with_max_bytes(GIT_OUTPUT_LIMIT)
                .with_overflow(OverflowMode::Error),
        );
    let output = JobRunner::new()
        .output_bytes(&command)
        .await
        .and_then(ProcessResult::ensure_success);

    match output {
        Ok(output) => Ok(output.into_stdout()),
        Err(error)
            if error
                .stderr()
                .is_some_and(|text| text.contains("not a git repository")) =>
        {
            Err(StaticPhpCliSourceError::Checkout(checkout.to_path_buf()))
        }
        Err(source) => Err(StaticPhpCliSourceError::Git {
            checkout: checkout.to_path_buf(),
            source,
        }),
    }
}

fn ensure_vendor(
    lock: &[u8],
    vendor: &Path,
    checkout: &Path,
) -> Result<(), StaticPhpCliSourceError> {
    let expected = package_index(lock).map_err(StaticPhpCliSourceError::LockFormat)?;
    let installed = bounded_read(&vendor.join("composer/installed.json"))
        .and_then(|bytes| package_index(&bytes))
        .map_err(|_| StaticPhpCliSourceError::Vendor(checkout.to_path_buf()))?;
    if expected != installed || !vendor.join("autoload.php").is_file() {
        return Err(StaticPhpCliSourceError::Vendor(checkout.to_path_buf()));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Packages {
    packages: Vec<Package>,
}

#[derive(Deserialize, PartialEq)]
struct Package {
    name: String,
    version: String,
    dist: Option<PackageReference>,
    source: Option<PackageReference>,
}

#[derive(Deserialize, Eq, PartialEq)]
struct PackageReference {
    reference: Option<String>,
}

fn package_index(bytes: &[u8]) -> io::Result<BTreeMap<String, Package>> {
    let mut packages = BTreeMap::new();
    for package in serde_json::from_slice::<Packages>(bytes)?.packages {
        if packages.insert(package.name.clone(), package).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate Composer package",
            ));
        }
    }
    Ok(packages)
}

fn bounded_read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > METADATA_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Composer metadata is too large",
        ));
    }
    Ok(bytes)
}

fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Errors returned when verifying or snapshotting a `static-php-cli` checkout.
#[derive(Debug, Error)]
pub enum StaticPhpCliSourceError {
    /// The supplied path does not identify a Git checkout.
    #[error("'{}' is not a static-php-cli source checkout.", .0.display())]
    Checkout(PathBuf),
    /// The checkout is at a different commit.
    #[error("The static-php-cli checkout is at commit {0}.")]
    Commit(String),
    /// The checkout export does not match the pinned Git archive.
    #[error("The static-php-cli source archive differs from the one used by Ripht.")]
    Digest,
    /// The checkout's Composer dependencies do not match its lock file.
    #[error("The installed dependencies at '{}' do not match composer.lock.", .0.display())]
    Vendor(PathBuf),
    /// The exported Composer lock is invalid.
    #[error("Couldn't read the exported static-php-cli composer.lock.")]
    LockFormat(#[source] io::Error),
    /// The checkout could not be read or copied.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Git could not read the checkout.
    #[error("Git couldn't read the static-php-cli checkout at '{}'.", .checkout.display())]
    Git {
        /// The checkout's root directory.
        checkout: PathBuf,
        /// How the Git command ended, with what it wrote to stderr.
        source: processkit::Error,
    },
    /// The Composer vendor tree cannot be snapshotted.
    #[error(transparent)]
    Copy(#[from] TreeIdentityError),
    /// The provider execution target is unsupported.
    #[error(transparent)]
    Target(#[from] HostTargetError),
    /// The version or digest does not form a valid provider identity.
    #[error(transparent)]
    Pin(#[from] LicenseManifestError),
}

impl StaticPhpCliSourceError {
    /// Returns a recovery command as argv for a checkout or Composer mismatch.
    pub fn next_command(&self, repository: &str, craft: &str) -> Option<Vec<String>> {
        match self {
            Self::Vendor(checkout) => Some(vec![
                "composer".to_owned(),
                "--working-dir".to_owned(),
                checkout.display().to_string(),
                "install".to_owned(),
                "--no-dev".to_owned(),
            ]),
            Self::Checkout(_) | Self::Commit(_) | Self::Digest => Some(vec![
                "sh".to_owned(),
                "-c".to_owned(),
                concat!(
                    "git clone -- \"$1\" static-php-cli && ",
                    "git -C static-php-cli checkout \"$2\" && ",
                    "composer --working-dir static-php-cli install --no-dev && ",
                    "ripht build --spc static-php-cli -- \"$3\""
                )
                .to_owned(),
                "ripht-spc-setup".to_owned(),
                repository.to_owned(),
                static_php_cli_source_commit().to_owned(),
                craft.to_owned(),
            ]),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &[u8] = br#"{"packages":[{"name":"example/console","version":"v7.4.8","dist":{"reference":"abc"},"source":{"reference":"def"}}]}"#;

    #[test]
    fn verifies_the_locked_versions_package_set_and_references() {
        let directory = tempfile::tempdir().unwrap();
        let vendor = directory.path().join("vendor");
        fs::create_dir_all(vendor.join("composer")).unwrap();
        fs::write(vendor.join("autoload.php"), "").unwrap();
        let installed = vendor.join("composer/installed.json");
        fs::write(&installed, LOCK).unwrap();
        ensure_vendor(LOCK, &vendor, directory.path()).unwrap();

        let text = std::str::from_utf8(LOCK).unwrap();
        for mismatch in [
            text.replace("v7.4.8", "v7.4.9"),
            text.replace("abc", "other-dist"),
            text.replace("def", "other-source"),
            "{\"packages\":[]}".to_owned(),
        ] {
            fs::write(&installed, mismatch).unwrap();
            let error = ensure_vendor(LOCK, &vendor, directory.path()).unwrap_err();
            let recovery = error
                .next_command("https://example.com/spc", "craft.yml")
                .unwrap();
            assert_eq!(recovery[0], "composer");
            assert_eq!(recovery[1], "--working-dir");
            assert_eq!(recovery[2], directory.path().to_str().unwrap());
            assert_eq!(recovery[3..], ["install", "--no-dev"]);
        }
    }
}
