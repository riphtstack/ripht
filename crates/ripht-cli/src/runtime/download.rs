use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use http::Uri;
use ripht::advanced::build::{PHP_SECURITY_FLOOR, PhpRelease};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use toml_edit::DocumentMut;

use super::Session;

const RELEASE_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const ARCHIVE_PREFIX: &str = concat!("ripht-", env!("CARGO_PKG_VERSION"), "-php");
const SOURCE_ARCHIVE: &str = concat!("ripht-", env!("CARGO_PKG_VERSION"), "-source.tar.gz");
const CHECKSUMS: &str = "SHA256SUMS";
const METADATA_LIMIT: u64 = 512 * 1024;
const ARCHIVE_LIMIT: u64 = 1024 * 1024 * 1024;

struct ReleaseSettings {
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
    fn read(home: &Path) -> io::Result<Self> {
        let path = home.join("config.toml");
        let mut settings = Self::default();
        let contents = match File::open(&path) {
            Ok(file) => read_text(file, METADATA_LIMIT)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(settings),
            Err(error) => return Err(error),
        };
        let config = contents.parse::<DocumentMut>().map_err(|error| {
            invalid(format!(
                "Check the release settings in {}. {error}",
                path.display()
            ))
        })?;
        if let Some(section) = config.get("release") {
            let section = section
                .as_table_like()
                .ok_or_else(|| invalid("[release] must be a table."))?;
            if let Some(base_url) = section.get("base_url") {
                let base_url = base_url
                    .as_str()
                    .ok_or_else(|| invalid("release.base_url must be a URL."))?;
                let (uri, _) = release_url(base_url)?;
                if uri.query().is_some() {
                    return Err(invalid("release.base_url must omit the query string."));
                }
                settings.base_url = base_url.trim_end_matches('/').to_owned();
            }
        }
        Ok(settings)
    }
}

struct Release {
    url: String,
    checksums: String,
}

#[derive(Clone, Copy)]
enum RequestedPhp<'a> {
    Exact(PhpRelease),
    Branch(&'a str),
}

impl<'a> RequestedPhp<'a> {
    fn parse(request: &'a str) -> Option<Self> {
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

    fn matches(self, release: PhpRelease) -> bool {
        match self {
            Self::Exact(version) => version == release,
            Self::Branch(branch) => branch == release.branch(),
        }
    }
}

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
                        Some("inputs"),
                        crate::problem::Problem::io(
                            "php_executable_missing",
                            "Ripht couldn't find its running executable.",
                            &error,
                        ),
                    )
                })?;
            let bundled_error =
                |error: Box<crate::problem::Problem>| self.problem(Some("inputs"), *error);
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
                "unsupported_platform",
                Some("download"),
                "Ripht's PHP downloads are available for macOS and for Linux with glibc, on arm64 and x86_64."
                    .to_owned(),
            )),
        };
        let fail = |error: io::Error| {
            use crate::problem::{Problem, Source};
            let code = "php_download_failed";
            let what = format!("Ripht couldn't download PHP {name}.");
            let problem = match error.kind() {
                io::ErrorKind::InvalidData => Problem::reported(code, format!("{what} {error}")),
                io::ErrorKind::NotFound if error.raw_os_error().is_none() => {
                    Problem::reported(code, format!("{what} {error}"))
                }
                _ => Problem::reported(code, what).external(Source::Os, error),
            };
            self.problem(Some("download"), problem)
        };
        let home = crate::host_commands::ripht_home()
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
        let Some((version, file)) = release.php_file(requested, platform) else {
            return Err(self.error(
                "php_download_unavailable",
                Some("download"),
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

impl Release {
    fn fetch(settings: &ReleaseSettings) -> io::Result<Self> {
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
                invalid(format!("Ripht {RELEASE_TAG} isn't published yet."))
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

    fn php_file(&self, requested: RequestedPhp<'_>, platform: &str) -> Option<(&str, &str)> {
        let suffix = format!("-{platform}.tar.gz");
        self.files()
            .filter_map(|(_, file)| {
                let version = file.strip_prefix(ARCHIVE_PREFIX)?.strip_suffix(&suffix)?;
                let release = PhpRelease::parse(version)?;
                requested
                    .matches(release)
                    .then_some((release, version, file))
            })
            .max_by_key(|(release, _, _)| *release)
            .map(|(_, version, file)| (version, file))
    }

    fn checksum(&self, name: &str) -> io::Result<String> {
        let mut found = self.files().filter(|(_, file)| *file == name);
        let (checksum, _) = found
            .next()
            .ok_or_else(|| invalid("The release does not list a checksum for this download."))?;
        if found.next().is_some()
            || checksum.len() != 64
            || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(invalid(
                "The release lists an invalid or repeated checksum for this download.",
            ));
        }
        Ok(checksum.to_ascii_lowercase())
    }

    fn verified_archive(
        &self,
        directory: &Path,
        file: &str,
        announcement: Option<&str>,
    ) -> io::Result<File> {
        let checksum = self.checksum(file)?;
        fs::create_dir_all(directory)?;
        let lock = File::open(directory)?;
        lock.lock()?;
        let path = directory.join(file);
        let mut stage = tempfile::tempfile_in(directory)?;
        let cached = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path);
        if let Ok(cached) = cached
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
        cached.persist(&path)?;
        lock.sync_all()?;
        // The verified bytes stay private through extraction.
        stage.rewind()?;
        Ok(stage)
    }
}

pub(super) fn source_archive(home: &Path, announce: bool) -> io::Result<File> {
    Release::fetch(&ReleaseSettings::read(home)?)?.verified_archive(
        &home.join("cache/releases").join(RELEASE_TAG),
        SOURCE_ARCHIVE,
        announce.then_some("Downloading the Rust source for this version of Ripht…"),
    )
}

fn verify(archive: &mut File, expected: &str) -> io::Result<bool> {
    archive.rewind()?;
    let mut digest = Sha256::new();
    io::copy(archive, &mut digest)?;
    archive.rewind()?;
    Ok(format!("{:x}", digest.finalize()) == expected)
}

fn release_url(value: &str) -> io::Result<(Uri, bool)> {
    let uri = value
        .parse::<Uri>()
        .map_err(|_| invalid("The release URL is invalid."))?;
    let authority = uri
        .authority()
        .filter(|authority| !authority.as_str().contains('@'))
        .ok_or_else(|| invalid("The release URL must name a server without credentials."))?;
    let loopback = matches!(authority.host(), "127.0.0.1" | "[::1]");
    match uri.scheme_str() {
        Some("https") => Ok((uri, false)),
        Some("http") if loopback => Ok((uri, true)),
        _ => Err(invalid(
            "The release URL must use HTTPS or local loopback HTTP.",
        )),
    }
}

fn fetch(url: &str, output: &mut impl Write, limit: u64, seconds: u32) -> io::Result<()> {
    let (_, loopback) = release_url(url)?;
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
