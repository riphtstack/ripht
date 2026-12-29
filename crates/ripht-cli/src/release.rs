//! Downloading and SHA-256 verifying archives from Ripht's GitHub releases.
//!
//! Reads optional `[release] base_url` overrides from `$RIPHT_HOME/config.toml`,
//! fetches the release's `SHA256SUMS` manifest via `curl` (HTTPS or loopback
//! HTTP only, with strict size and redirect limits), picks the newest archive
//! matching a PHP branch or exact version, caches verified downloads under
//! `$RIPHT_HOME/cache/releases/<tag>`, and returns a private verified file
//! handle for extraction.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use http::Uri;
use ripht::advanced::execution::php_path;
use ripht_runtime_manifest::{PHP_SECURITY_FLOOR, PhpRelease, is_sha256};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use toml_edit::{Document, Item};

use crate::problem::toml_reason;

pub(crate) const RELEASE_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const CHECKSUMS: &str = "SHA256SUMS";
const METADATA_LIMIT: u64 = 512 * 1024;
const ARCHIVE_LIMIT: u64 = 1024 * 1024 * 1024;

pub(crate) struct ReleaseSettings {
    base_url: String,
}

impl Default for ReleaseSettings {
    fn default() -> Self {
        Self {
            base_url: "https://github.com/riphtstack/ripht/releases/download".to_owned(),
        }
    }
}

impl ReleaseSettings {
    pub(crate) fn read(home: &Path) -> io::Result<Self> {
        let path = home.join("config.toml");
        let mut settings = Self::default();
        let contents = match File::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(settings),
            opened => opened
                .and_then(|file| read_text(file, METADATA_LIMIT))
                .map_err(|error| {
                    let text = format!("'{}': {error}", php_path(&path).display());
                    io::Error::new(error.kind(), text)
                })?,
        };
        let config = Document::parse(contents.as_str()).map_err(|error| {
            invalid(format!(
                "Check '{}'. {}.",
                php_path(&path).display(),
                toml_reason(&error)
            ))
        })?;
        let refused = |setting: &str, item: &Item, reason: &str| {
            let line = item.span().map_or(String::new(), |span| {
                let line = contents[..span.start].matches('\n').count() + 1;
                format!(" (line {line})")
            });
            invalid(format!(
                "{setting} in '{}'{line} {reason}.",
                php_path(&path).display()
            ))
        };
        if let Some(section) = config.get("release") {
            let base_url = section
                .as_table_like()
                .ok_or_else(|| refused("[release]", section, "must be a table"))?
                .get("base_url");
            if let Some(item) = base_url {
                let refused = |reason| refused("[release] base_url", item, reason);
                let base_url = item.as_str().ok_or_else(|| refused(NOT_A_URL))?;
                let (uri, _) = release_url(base_url).map_err(refused)?;
                if uri.query().is_some() {
                    return Err(refused("must have no query string"));
                }
                settings.base_url = base_url.trim_end_matches('/').to_owned();
            }
        }
        Ok(settings)
    }
}

pub(crate) struct Release {
    url: String,
    checksums: String,
}

#[derive(Clone, Copy)]
pub(crate) enum RequestedPhp<'a> {
    Exact(PhpRelease),
    Branch(&'a str),
}

impl<'a> RequestedPhp<'a> {
    pub(crate) fn parse(request: &'a str) -> Option<Self> {
        if let Some(version) = PhpRelease::parse(request) {
            let branch = version.branch();
            return PHP_SECURITY_FLOOR
                .iter()
                .any(|(candidate, _)| *candidate == branch)
                .then_some(Self::Exact(version));
        }
        PHP_SECURITY_FLOOR
            .iter()
            .any(|(branch, _)| *branch == request)
            .then_some(Self::Branch(request))
    }

    /// Whether this Ripht's release has the requested PHP: every branch, and of
    /// each branch the version that Ripht is built with.
    pub(crate) fn is_released(self) -> bool {
        match self {
            Self::Exact(version) => PHP_SECURITY_FLOOR
                .iter()
                .map(|(_, floor)| *floor)
                .chain([ripht::execution::PHP_VERSION])
                .any(|released| PhpRelease::parse(released) == Some(version)),
            Self::Branch(_) => true,
        }
    }

    pub(crate) fn branch(self) -> String {
        match self {
            Self::Exact(version) => version.branch(),
            Self::Branch(branch) => branch.to_owned(),
        }
    }

    pub(crate) fn matches(self, release: PhpRelease) -> bool {
        match self {
            Self::Exact(version) => version == release,
            Self::Branch(branch) => branch == release.branch(),
        }
    }
}

impl Release {
    pub(crate) fn fetch(settings: &ReleaseSettings) -> io::Result<Self> {
        let url = format!("{}/{RELEASE_TAG}", settings.base_url);
        let mut bytes = Vec::new();
        fetch(
            &format!("{url}/{CHECKSUMS}"),
            &mut bytes,
            METADATA_LIMIT,
            30,
        )
        .map_err(|error| {
            if error.to_string().contains("returned error: 404") {
                invalid(format!("Ripht {RELEASE_TAG} is not published yet."))
            } else {
                error
            }
        })?;
        let checksums = String::from_utf8(bytes).map_err(io::Error::other)?;
        Ok(Self { url, checksums })
    }

    /// Each listed file's checksum and name.
    fn files(&self) -> impl Iterator<Item = (&str, &str)> {
        self.checksums.lines().filter_map(|line| {
            let (checksum, file) = line.split_once(' ')?;
            Some((checksum, file.strip_prefix([' ', '*'])?))
        })
    }

    /// The newest listed `<prefix><php version><suffix>` file the request matches,
    /// with its PHP version.
    pub(crate) fn php_file(
        &self,
        requested: RequestedPhp<'_>,
        prefix: &str,
        suffix: &str,
    ) -> Option<(&str, &str)> {
        self.files()
            .filter_map(|(_, file)| {
                let version = file.strip_prefix(prefix)?.strip_suffix(suffix)?;
                let release = PhpRelease::parse(version)?;
                requested
                    .matches(release)
                    .then_some((release, version, file))
            })
            .max_by_key(|(release, _, _)| *release)
            .map(|(_, version, file)| (version, file))
    }

    pub(crate) fn checksum(&self, name: &str) -> io::Result<String> {
        let mut found = self.files().filter(|(_, file)| *file == name);
        let (checksum, _) = found
            .next()
            .ok_or_else(|| invalid("The release does not list a checksum for this download."))?;
        if found.next().is_some() || !is_sha256(checksum) {
            return Err(invalid(
                "The release lists an invalid or repeated checksum for this download.",
            ));
        }
        Ok(checksum.to_ascii_lowercase())
    }

    pub(crate) fn verified_archive(
        &self,
        directory: &Path,
        file: &str,
        announcement: Option<&str>,
    ) -> io::Result<File> {
        let checksum = self.checksum(file)?;
        fs::create_dir_all(directory)?;
        let lock = lock_directory(directory, announcement.is_some())?;
        let path = directory.join(file);
        let mut stage = tempfile::tempfile_in(directory)?;
        if let Ok(cached) = open_cached(&path)
            && cached.metadata()?.is_file()
            && io::copy(&mut cached.take(ARCHIVE_LIMIT + 1), &mut stage)? <= ARCHIVE_LIMIT
            && verify(&mut stage, &checksum)?
        {
            return Ok(stage);
        }
        match fs::remove_file(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        stage.set_len(0)?;
        stage.rewind()?;
        if let Some(message) = announcement {
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
        fetch(
            &format!("{}/{file}", self.url),
            &mut stage,
            ARCHIVE_LIMIT,
            300,
        )?;
        if !verify(&mut stage, &checksum)? {
            return Err(invalid(
                "The downloaded file does not match the release checksum.",
            ));
        }
        let mut cached = NamedTempFile::new_in(directory)?;
        io::copy(&mut stage, &mut cached)?;
        cached.as_file().sync_all()?;
        crate::replace::persist(cached, &path)?;
        crate::replace::sync_directory(&lock)?;
        // The verified bytes stay private through extraction.
        stage.rewind()?;
        Ok(stage)
    }
}

/// Holds `directory`'s exclusive lock while the returned file stays open.
#[cfg(unix)]
fn lock_directory(directory: &Path, announces: bool) -> io::Result<File> {
    let lock = File::open(directory)?;
    crate::waiting::lock(&lock, announces)?;
    Ok(lock)
}

/// Holds `directory`'s exclusive lock while the returned file stays open. Windows
/// cannot lock a directory, so a lock file inside it stands in.
#[cfg(windows)]
fn lock_directory(directory: &Path, announces: bool) -> io::Result<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(".lock"))?;
    crate::waiting::lock(&lock, announces)?;
    Ok(lock)
}

/// Opens a cached download, refusing a link in its place.
#[cfg(unix)]
fn open_cached(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Opens a cached download, refusing a link in its place.
#[cfg(windows)]
fn open_cached(path: &Path) -> io::Result<File> {
    if fs::symlink_metadata(path)?.is_symlink() {
        return Err(invalid("The cached download is a link."));
    }
    File::open(path)
}

fn verify(archive: &mut File, expected: &str) -> io::Result<bool> {
    archive.rewind()?;
    let mut digest = Sha256::new();
    io::copy(archive, &mut digest)?;
    archive.rewind()?;
    Ok(format!("{:x}", digest.finalize()) == expected)
}

const NOT_A_URL: &str = "must be a URL";

/// `value` as a URL, and whether it leads to this computer; otherwise what is
/// wrong with it.
fn release_url(value: &str) -> Result<(Uri, bool), &'static str> {
    let uri = value.parse::<Uri>().map_err(|_| NOT_A_URL)?;
    let authority = uri
        .authority()
        .filter(|authority| !authority.as_str().contains('@'))
        .ok_or("must name a server, without a user name or password")?;
    let loopback = matches!(authority.host(), "127.0.0.1" | "[::1]");
    match uri.scheme_str() {
        Some("https") => Ok((uri, false)),
        Some("http") if loopback => Ok((uri, true)),
        _ => Err("must use HTTPS, or HTTP on 127.0.0.1 or [::1]"),
    }
}

fn fetch(url: &str, output: &mut impl Write, limit: u64, seconds: u32) -> io::Result<()> {
    let (_, loopback) =
        release_url(url).map_err(|reason| invalid(format!("The release URL {reason}.")))?;
    let mut diagnostics = tempfile::tempfile()?;
    let mut command = Command::new("curl");
    command
        .args([
            "--disable",
            "--globoff",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            // macOS's curl doesn't retry an HTTP/2 error.
            "--http1.1",
            "--connect-timeout",
            "5",
            "--max-time",
        ])
        .arg(seconds.to_string())
        // A transfer that used up its time isn't retried: its bytes are already in `output`.
        .args(["--retry", "3", "--retry-max-time"])
        .arg(seconds.to_string())
        .arg("--max-filesize")
        .arg(limit.to_string())
        .args([
            "--max-redirs",
            if loopback { "0" } else { "5" },
            "--proto",
            if loopback { "=http" } else { "=https" },
            "--proto-redir",
            "=https",
        ]);
    if loopback {
        command.args(["--proxy", ""]);
    }
    let mut child = command
        .args(["--url", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(diagnostics.try_clone()?)
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                io::Error::new(error.kind(), "Install curl to download PHP builds.")
            } else {
                error
            }
        })?;
    let stdout = child.stdout.take().expect("curl stdout is piped");
    let copied = io::copy(&mut stdout.take(limit + 1), output);
    if !matches!(copied, Ok(bytes) if bytes <= limit) {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let copied = copied?;
    if copied > limit {
        return Err(invalid("The response exceeds the download size limit."));
    }
    // Some curl versions exit 0 without a body when the server's Retry-After is too long.
    if !status.success() || copied == 0 {
        diagnostics.rewind()?;
        let mut text = Vec::new();
        diagnostics.take(4096).read_to_end(&mut text)?;
        let text = String::from_utf8_lossy(&text);
        // Each attempt adds a line.
        let last = text
            .lines()
            .last()
            .unwrap_or("The server sent an empty file.");
        return Err(io::Error::other(last.to_owned()));
    }
    Ok(())
}

fn read_text(file: File, byte_limit: u64) -> io::Result<String> {
    let mut text = String::new();
    file.take(byte_limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > byte_limit {
        return Err(invalid("The release configuration is too large."));
    }
    Ok(text)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_matching_prefix_zip_is_chosen_over_the_binary_zip() {
        let digest = "a".repeat(64);
        let release = Release {
            url: String::new(),
            checksums: [
                "ripht-0.4.0-php8.5.14-windows-x86_64.zip",
                "ripht-prefix-0.4.0-php8.5.13-windows-x86_64.zip",
                "ripht-prefix-0.4.0-php8.5.14-windows-x86_64.zip",
                "ripht-prefix-0.4.0-php8.6.1-windows-x86_64.zip",
            ]
            .map(|file| format!("{digest}  {file}\n"))
            .concat(),
        };

        let chosen = release.php_file(
            RequestedPhp::parse("8.5").unwrap(),
            "ripht-prefix-0.4.0-php",
            "-windows-x86_64.zip",
        );

        assert_eq!(
            chosen,
            Some(("8.5.14", "ripht-prefix-0.4.0-php8.5.14-windows-x86_64.zip"))
        );
    }
}
