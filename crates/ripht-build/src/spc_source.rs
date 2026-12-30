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
        #[cfg(all(feature = "test-support", debug_assertions))]
        if std::env::var_os("RIPHT_TEST_SPC").as_deref() == Some(input.as_os_str()) {
            let directory = workspace.canonicalize()?.join("spc-source");
            fs::create_dir_all(directory.join("bin"))?;
            let fixture = include_bytes!("../tests/fixtures/spc.php");
            fs::write(directory.join("bin/spc"), fixture)?;
            return Ok(Self {
                directory,
                lock_sha256: hex_digest(fixture),
            });
        }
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
            return Err(StaticPhpCliSourceError::Commit {
                checkout: checkout.to_path_buf(),
                found: found.trim().to_owned(),
            });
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
        let found = hex_digest(&archive);
        if found != SOURCE_SHA256 {
            return Err(StaticPhpCliSourceError::Digest {
                checkout: checkout.to_path_buf(),
                found,
            });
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
        .timeout(Duration::from_secs(30))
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
#[derive(Debug)]
pub enum StaticPhpCliSourceError {
    /// The supplied path does not identify a Git checkout.
    Checkout(PathBuf),
    /// The checkout is at a different commit.
    Commit {
        /// The checkout's root directory.
        checkout: PathBuf,
        /// The commit the checkout is at.
        found: String,
    },
    /// The checkout export does not match the pinned Git archive.
    Digest {
        /// The checkout's root directory.
        checkout: PathBuf,
        /// The SHA-256 of the archive Git exported.
        found: String,
    },
    /// The checkout's Composer dependencies do not match its lock file.
    Vendor(PathBuf),
    /// The exported Composer lock is invalid.
    LockFormat(io::Error),
    /// The checkout could not be read or copied.
    Io(io::Error),
    /// Git could not read the checkout.
    Git {
        /// The checkout's root directory.
        checkout: PathBuf,
        /// How the Git command ended, with what it wrote to stderr.
        source: processkit::Error,
    },
    /// The Composer vendor tree cannot be snapshotted.
    Copy(TreeIdentityError),
    /// The provider execution target is unsupported.
    Target(HostTargetError),
    /// The version or digest does not form a valid provider identity.
    Pin(LicenseManifestError),
}

impl std::error::Error for StaticPhpCliSourceError {}

impl std::fmt::Display for StaticPhpCliSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Checkout(path) => write!(
                f,
                "'{}' is not a static-php-cli source checkout.",
                path.display()
            ),
            Self::Commit { checkout, found } => write!(
                f,
                "The static-php-cli checkout at '{}' is at commit {found}. Ripht builds PHP with commit {}.",
                checkout.display(),
                static_php_cli_source_commit()
            ),
            Self::Digest { checkout, found } => write!(
                f,
                "Git exports other files from the static-php-cli checkout at '{}' than Ripht uses: SHA-256 {found} instead of {SOURCE_SHA256}. Clone static-php-cli into a new directory.",
                checkout.display()
            ),
            Self::Vendor(path) => write!(
                f,
                "The installed dependencies at '{}' do not match composer.lock.",
                path.display()
            ),
            Self::LockFormat(error) => write!(
                f,
                "Couldn't read the exported static-php-cli composer.lock: {error}"
            ),
            Self::Io(error) => error.fmt(f),
            Self::Git { checkout, source } => {
                write!(
                    f,
                    "Git couldn't read the static-php-cli checkout at '{}': ",
                    checkout.display()
                )?;
                match source.stderr().map(str::trim) {
                    Some(text) if !text.is_empty() => {
                        f.write_str(&text.lines().map(str::trim).collect::<Vec<_>>().join(" "))
                    }
                    _ => source.fmt(f),
                }
            }
            Self::Copy(error) => error.fmt(f),
            Self::Target(error) => error.fmt(f),
            Self::Pin(error) => error.fmt(f),
        }
    }
}

impl From<io::Error> for StaticPhpCliSourceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<TreeIdentityError> for StaticPhpCliSourceError {
    fn from(error: TreeIdentityError) -> Self {
        Self::Copy(error)
    }
}

impl From<HostTargetError> for StaticPhpCliSourceError {
    fn from(error: HostTargetError) -> Self {
        Self::Target(error)
    }
}

impl From<LicenseManifestError> for StaticPhpCliSourceError {
    fn from(error: LicenseManifestError) -> Self {
        Self::Pin(error)
    }
}

impl StaticPhpCliSourceError {
    /// Returns a recovery command as argv for a checkout or Composer mismatch.
    ///
    /// A command that prepares a checkout ends with `ripht build --spc <checkout>`
    /// and `build_arguments`.
    pub fn next_command(
        &self,
        repository: &str,
        build_arguments: &[String],
    ) -> Option<Vec<String>> {
        let prepare = |obtain: &str, checkout: &str| {
            let script = format!(
                "{obtain} && git -C \"$0\" checkout \"$2\" && \
                 composer --working-dir \"$0\" install --no-dev && \
                 shift 2 && ripht build --spc \"$0\" \"$@\""
            );
            let mut command = vec!["sh".to_owned(), "-c".to_owned(), script];
            command
                .extend([checkout, repository, static_php_cli_source_commit()].map(str::to_owned));
            command.extend_from_slice(build_arguments);

            command
        };

        match self {
            Self::Vendor(checkout) => Some(vec![
                "composer".to_owned(),
                "--working-dir".to_owned(),
                checkout.display().to_string(),
                "install".to_owned(),
                "--no-dev".to_owned(),
            ]),
            Self::Checkout(_) => Some(prepare("git clone -- \"$1\" \"$0\"", "static-php-cli")),
            Self::Commit { checkout, .. } => Some(prepare(
                "git -C \"$0\" fetch -- \"$1\" \"$2\"",
                &checkout.to_string_lossy(),
            )),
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
                .next_command("https://example.com/spc", &["craft.yml".to_owned()])
                .unwrap();
            assert_eq!(recovery[0], "composer");
            assert_eq!(recovery[1], "--working-dir");
            assert_eq!(recovery[2], directory.path().to_str().unwrap());
            assert_eq!(recovery[3..], ["install", "--no-dev"]);
        }
    }
}
