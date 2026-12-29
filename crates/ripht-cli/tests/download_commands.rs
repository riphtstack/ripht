#![cfg(all(
    feature = "test-support",
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu")),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

mod support;
use support::{
    TempDirectory, json_report, ripht_command, tempdir, write_bundle_with_worker_binary,
};

const TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const EXISTING: &str = "8.4.29";
const DOWNLOAD: &str = "8.5.14";
const PLATFORM: &str = match (cfg!(target_os = "macos"), cfg!(target_arch = "aarch64")) {
    (true, true) => "macos-arm64",
    (true, false) => "macos-x86_64",
    (false, true) => "linux-glibc-arm64",
    (false, false) => "linux-glibc-x86_64",
};

struct Project {
    root: TempDirectory,
}

impl Project {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let project = Self { root };
        let bundle = project.root.path().join("existing");
        write_runtime(&bundle, EXISTING);
        project.command(&["add", bundle.to_str().unwrap()], true);
        project.command(&["use", EXISTING, "--global"], true);
        project
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn command(&self, args: &[&str], ok: bool) -> Value {
        let output = ripht_command(self.root.path())
            .env("RIPHT_HOME", self.home())
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        json_report(&output, args[0], ok)
    }

    fn registry(&self, server: &Server) {
        fs::write(
            self.home().join("config.toml"),
            format!("[release]\nbase_url = {:?}\n", server.url),
        )
        .unwrap();
    }
}

#[test]
fn use_reads_its_prerelease_and_replaces_a_tampered_cache_entry() {
    let project = Project::new();
    let bytes = release_archive(project.root.path(), DOWNLOAD);
    let name = filename(DOWNLOAD);
    let server = Server::new(&name, digest(&bytes), bytes.clone());
    project.registry(&server);
    let cache = project.home().join("cache/releases").join(TAG);
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join(&name), b"partial download").unwrap();

    let used = project.command(&["use", "8.5", "--global"], true);
    assert_eq!(used["data"]["version"], DOWNLOAD);
    assert_eq!(used["data"]["default"], DOWNLOAD);
    assert_eq!(fs::read(cache.join(&name)).unwrap(), bytes);
    project.command(&["use", EXISTING, "--global"], true);
    project.command(&["remove", DOWNLOAD], true);
    let again = project.command(&["use", DOWNLOAD, "--global"], true);
    assert_eq!(again["data"]["default"], DOWNLOAD);

    let sums = format!("/{TAG}/SHA256SUMS");
    assert_eq!(
        *server.requests.lock().unwrap(),
        [sums.clone(), format!("/{TAG}/{name}"), sums]
    );
}

#[test]
fn a_busy_server_is_asked_again() {
    let project = Project::new();
    let bytes = release_archive(project.root.path(), DOWNLOAD);
    let name = filename(DOWNLOAD);
    let server = Server::start(release_files(&name, &digest(&bytes), bytes), 1);
    project.registry(&server);

    let used = project.command(&["use", DOWNLOAD, "--global"], true);

    assert_eq!(used["data"]["default"], DOWNLOAD);
    let sums = format!("/{TAG}/SHA256SUMS");
    assert_eq!(
        *server.requests.lock().unwrap(),
        [sums.clone(), sums, format!("/{TAG}/{name}")]
    );
}

#[test]
fn a_server_that_stays_busy_is_reported_once() {
    let project = Project::new();
    let server = Server::start(BTreeMap::new(), usize::MAX);
    project.registry(&server);
    server.retry_after.store(1, Ordering::Relaxed);

    let failed = project.command(&["use", DOWNLOAD, "--global"], false);

    assert_eq!(failed["error"]["code"], "php_download_failed");
    assert_eq!(
        failed["error"]["detail"],
        "curl: (22) The requested URL returned error: 503"
    );
}

#[test]
fn a_refused_release_setting_is_named_with_its_file_and_line() {
    let project = Project::new();
    let config = project.home().join("config.toml");
    let base_url = |line, reason| {
        format!(
            "[release] base_url in '{}' (line {line}) {reason}.",
            config.display()
        )
    };

    for (text, message) in [
        (
            "[release]\nbase_url = 'http://192.0.2.1'\n",
            base_url(2, "must use HTTPS, or HTTP on 127.0.0.1 or [::1]"),
        ),
        (
            "[release]\r\n\r\nbase_url = 'https://127.0.0.1/?a=1'\r\n",
            base_url(3, "must have no query string"),
        ),
        (
            "release.base_url = 'https://ana@127.0.0.1'\n",
            base_url(1, "must name a server, without a user name or password"),
        ),
        (
            "[release]\nbase_url = '127.0.0.1 '\n",
            base_url(2, "must be a URL"),
        ),
        ("[release]\nbase_url = 4\n", base_url(2, "must be a URL")),
        (
            "release = 4\n",
            format!(
                "[release] in '{}' (line 1) must be a table.",
                config.display()
            ),
        ),
        (
            "[release]\nbase_url = \n",
            format!(
                "Check '{}'. TOML parse error at line 2, column 12: string values must be quoted, expected literal string.",
                config.display()
            ),
        ),
    ] {
        fs::write(&config, text).unwrap();

        let failed = project.command(&["use", DOWNLOAD, "--global"], false);

        assert_eq!(
            failed["error"]["message"],
            format!("Ripht could not download PHP {DOWNLOAD}. {message}"),
            "{text}"
        );
    }

    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    let failed = project.command(&["use", DOWNLOAD, "--global"], false);
    assert_eq!(
        failed["error"]["detail"],
        format!("'{}': Is a directory (os error 21)", config.display())
    );
}

#[test]
fn a_wait_longer_than_the_download_allows_fails_it() {
    let project = Project::new();
    let server = Server::start(BTreeMap::new(), usize::MAX);
    project.registry(&server);
    server.retry_after.store(120, Ordering::Relaxed);

    let failed = project.command(&["use", DOWNLOAD, "--global"], false);

    assert_eq!(failed["error"]["code"], "php_download_failed");
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[test]
fn an_unpublished_release_is_reported_without_a_retry() {
    let project = Project::new();
    let server = Server::start(BTreeMap::new(), 0);
    project.registry(&server);

    let failed = project.command(&["use", DOWNLOAD, "--global"], false);

    assert_eq!(failed["error"]["code"], "php_download_failed");
    assert_eq!(
        failed["error"]["message"],
        format!("Ripht could not download PHP {DOWNLOAD}. Ripht {TAG} is not published yet.")
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[test]
fn an_invalid_checksum_leaves_the_default_and_project_pin_in_place() {
    let project = Project::new();
    let pin = format!("[php]\nbuild = '{EXISTING}'\n");
    let config = project.root.path().join("ripht.toml");
    fs::write(&config, &pin).unwrap();
    let server = Server::new(
        &filename(DOWNLOAD),
        "0".repeat(64),
        b"incomplete PHP download".to_vec(),
    );
    drop(std::net::TcpStream::connect(server.url.strip_prefix("http://").unwrap()).unwrap());
    project.registry(&server);
    let failed = project.command(&["use", DOWNLOAD], false);
    assert_eq!(failed["error"]["code"], "php_download_failed");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("release checksum")
    );
    assert_eq!(fs::read_to_string(config).unwrap(), pin);
    assert_eq!(project.command(&["use"], true)["data"]["default"], EXISTING);
    assert!(
        !project
            .home()
            .join("cache/releases")
            .join(TAG)
            .join(filename(DOWNLOAD))
            .exists()
    );
}

#[test]
fn a_verified_download_can_only_contain_safe_relative_paths() {
    let project = Project::new();
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    header.as_mut_bytes()[..3].copy_from_slice(b"../");
    header.set_cksum();
    archive.append(&header, std::io::empty()).unwrap();
    let bytes = archive.into_inner().unwrap();
    let server = Server::new(&filename(DOWNLOAD), digest(&bytes), bytes);
    project.registry(&server);
    let failed = project.command(&["use", DOWNLOAD, "--global"], false);
    assert_eq!(failed["error"]["code"], "build_load_failed");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("as a PHP build: the archive contains an invalid path.")
    );
    assert_eq!(project.command(&["use"], true)["data"]["default"], EXISTING);
}

#[test]
fn a_verified_archive_for_a_different_php_version_refuses_to_switch() {
    let project = Project::new();
    let bytes = release_archive(project.root.path(), EXISTING);
    let server = Server::new(&filename(DOWNLOAD), digest(&bytes), bytes);
    project.registry(&server);
    let failed = project.command(&["use", DOWNLOAD, "--global"], false);
    assert_eq!(failed["error"]["code"], "download_php_mismatch");
    assert_eq!(project.command(&["use"], true)["data"]["default"], EXISTING);
}

fn filename(php: &str) -> String {
    format!(
        "ripht-{}-php{php}-{PLATFORM}.tar.gz",
        env!("CARGO_PKG_VERSION")
    )
}

fn write_runtime(root: &Path, version: &str) {
    fs::create_dir_all(root).unwrap();
    let worker = tempfile::NamedTempFile::new().unwrap();
    fs::write(
        worker.path(),
        format!("#!/bin/sh\nprintf '%s' '{version}'\n"),
    )
    .unwrap();
    fs::set_permissions(worker.path(), fs::Permissions::from_mode(0o700)).unwrap();
    write_bundle_with_worker_binary(root, worker.path(), version);
}

fn release_archive(root: &Path, version: &str) -> Vec<u8> {
    let runtime = root.join("archive-runtime");
    write_runtime(&runtime, version);
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(encoder);
    tar.append_dir_all("release/runtime", runtime).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn release_files(name: &str, checksum: &str, archive: Vec<u8>) -> BTreeMap<String, Vec<u8>> {
    let other = "0".repeat(64);
    let sums = format!(
        "{other}  install.sh\n{other}  {}\n{checksum}  {name}\n",
        filename(EXISTING)
    );
    BTreeMap::from([
        (format!("/{TAG}/SHA256SUMS"), sums.into_bytes()),
        (format!("/{TAG}/{name}"), archive),
    ])
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    /// Seconds each 503 asks the client to wait; 0 asks for none.
    retry_after: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn new(name: &str, checksum: String, archive: Vec<u8>) -> Self {
        Self::start(release_files(name, &checksum, archive), 0)
    }

    /// Responds to the first `busy` requests with a 503.
    fn start(files: BTreeMap<String, Vec<u8>>, busy: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::clone(&requests);
        let retry_after = Arc::new(AtomicU64::new(0));
        let wait = Arc::clone(&retry_after);
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                // macOS hands the accepted socket the listener's non-blocking mode,
                // which would ignore the timeouts and drop half-received requests.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request = String::new();
                match reader.read_line(&mut request) {
                    Ok(0) => continue,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                }
                let Some(path) = request
                    .strip_prefix("GET ")
                    .and_then(|line| line.split_whitespace().next())
                else {
                    continue;
                };
                let headers_complete = reader
                    .lines()
                    .map_while(Result::ok)
                    .any(|line| line.is_empty());
                if !headers_complete {
                    continue;
                }
                let request_count = {
                    let mut sent = sent.lock().unwrap();
                    sent.push(path.to_owned());
                    sent.len()
                };
                let (status, body): (&str, &[u8]) = match files.get(path) {
                    _ if request_count <= busy => ("503 Service Unavailable", &[]),
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", &[]),
                };
                let retry_after = match wait.load(Ordering::Relaxed) {
                    0 => String::new(),
                    seconds => format!("Retry-After: {seconds}\r\n"),
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{retry_after}Connection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });
        Self {
            url,
            requests,
            retry_after,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}
