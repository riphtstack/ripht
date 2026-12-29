//! Checks a packaged release the way its users run it: the extracted tarball's
//! `bin/php` and `bin/ripht`, its NOTICE, its iconv, and the tools that run
//! PHP again through `PHP_BINARY`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use ripht_runtime_manifest::RuntimeProfile;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::release_package::{
    acknowledgments, is_lgpl, php_branch, regular_files, required_statements,
};
use super::{DynResult, workspace_root};

const ICONV_ROUND_TRIP: &str =
    include_str!("../../crates/ripht-cli/tests/fixtures/iconv_round_trip.php");
const SEPARATE_PROCESS_TEST: &str =
    include_str!("../../crates/ripht-cli/tests/fixtures/phpunit/SeparateTest.php");
/// Prints the PostgreSQL extensions a release build lacks. `pgsql` loads only as
/// `pdo_pgsql`'s dependency, so it is named on its own.
const MISSING_POSTGRES_EXTENSIONS: &str = r#"echo implode(" ", array_filter(["pgsql", "pdo_pgsql"], fn ($name) => !extension_loaded($name)));"#;
const CLOSED_READER_DEADLINE: Duration = Duration::from_secs(10);
/// A first serve on a macOS x86_64 runner has taken over a minute to log its
/// first line.
const FIRST_SERVE_DEADLINE: Duration = Duration::from_secs(180);
const SERVER_DEADLINE: Duration = Duration::from_secs(20);
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);
const MACOS_SYSTEM_ICONV: &str = "/usr/lib/libiconv.2.dylib";

/// The newest glibc a Linux release may require: Ubuntu 22.04's, the image
/// release tarballs are built on. A release supports this glibc and newer.
const GLIBC_FLOOR: [u32; 2] = [2, 35];

/// The PHP License 3.01's clause 6 acknowledgment, which every release ships.
const PHP_ACKNOWLEDGMENT: &str = "This product includes PHP software";

/// The NOTICE's offer to relink `bin/ripht` against modified LGPL parts.
const RELINK_OFFER: &str = "To relink bin/ripht against a modified copy";

/// The prefixes of the tarball paths a NOTICE cites.
const CITED_PATHS: &[&str] = &["LICENSE", "THIRD-PARTY/", "bin/", "runtime/"];

#[derive(Debug, Args)]
pub(crate) struct CheckRelease {
    /// The package-release output: the tarball, the released sources and
    /// `SHA256SUMS`.
    #[arg(long)]
    dist: PathBuf,

    /// The PHP version the tarball must carry.
    #[arg(long)]
    php_pin: String,

    /// A `composer.phar` to run an `@php` script with.
    #[arg(long)]
    composer: Option<PathBuf>,

    /// A `phpunit.phar` to run `#[RunInSeparateProcess]` tests with.
    #[arg(long)]
    phpunit: Option<PathBuf>,
}

/// One line per check; the failures counted for the exit status.
#[derive(Default)]
struct Report {
    failures: usize,
}

impl Report {
    fn record(&mut self, name: &str, result: DynResult<String>) {
        match result {
            Ok(detail) => println!("ok    {name}: {detail}"),
            Err(error) => {
                self.failures += 1;
                println!("FAIL  {name}: {error}");
            }
        }
    }

    /// Records `check` run on `tool`. Without one it is skipped, or fails when
    /// `required`, a comma-separated list of tool names, names `name`.
    fn record_tool(
        &mut self,
        check: &str,
        name: &str,
        tool: Option<&Path>,
        required: &str,
        run: impl FnOnce(&Path) -> DynResult<String>,
    ) {
        match tool {
            Some(tool) => self.record(check, run(tool)),
            None if required.split(',').any(|listed| listed.trim() == name) => self.record(
                check,
                Err(format!("RIPHT_REQUIRE_TOOLS requires {name}: pass --{name}").into()),
            ),
            None => println!("skip  {check}: no --{name}"),
        }
    }

    fn finish(self) -> DynResult<()> {
        if self.failures == 0 {
            return Ok(());
        }
        Err(io::Error::other(format!("{} release checks failed", self.failures)).into())
    }
}

pub(crate) fn run(args: CheckRelease) -> DynResult<()> {
    let mut report = Report::default();
    report.record("SHA256SUMS", Ok(ensure_checksums(&args.dist)?));

    let scratch = tempfile::tempdir()?;
    let root = extract(&args.dist, &scratch.path().join("release"))?;
    let php = root.join("bin/php");
    let ripht = root.join("bin/ripht");
    let pin = args.php_pin.as_str();
    let php_r = |code: &str| stdout(Command::new(&php).args(["-r", code]));
    let echo_version = "echo PHP_VERSION;";

    report.record(
        "php -v",
        stdout(Command::new(&php).arg("-v")).and_then(|banner| {
            let first = banner.lines().next().unwrap_or_default().to_string();
            if first.starts_with(&format!("PHP {pin} ")) {
                return Ok(first);
            }
            Err(format!("the banner names another version: {first}").into())
        }),
    );
    report.record(
        "PHP_VERSION",
        php_r(echo_version).and_then(|printed| ensure_output(printed, pin)),
    );
    report.record(
        "session.upload_progress.enabled",
        php_r(r#"echo ini_get("session.upload_progress.enabled");"#)
            .and_then(|printed| ensure_output(printed, "0")),
    );
    report.record(
        "extension_dir",
        fs::canonicalize(&root)
            .map_err(Into::into)
            .and_then(|root| {
                let expected = root.join("lib/php/extensions");
                php_r(r#"echo ini_get("extension_dir");"#)
                    .and_then(|printed| ensure_output(printed, &expected.display().to_string()))
            }),
    );
    report.record("PHP_BINARY runs php", php_binary_runs_php(&php, pin));
    report.record(
        "ripht run",
        stdout(Command::new(&ripht).args(["run", "-r", echo_version]))
            .and_then(|printed| ensure_output(printed, pin)),
    );
    report.record(
        "pgsql and pdo_pgsql",
        php_r(MISSING_POSTGRES_EXTENSIONS).and_then(all_loaded),
    );
    report.record(
        "pgsql and pdo_pgsql under ripht run",
        stdout(Command::new(&ripht).args(["run", "-r", MISSING_POSTGRES_EXTENSIONS]))
            .and_then(all_loaded),
    );
    report.record("NOTICE", ensure_notice(&root, &args.dist, pin));
    report.record(
        "closed reader",
        closed_reader(
            Command::new(&php).args([
                "-r",
                r#"while (true) { echo str_repeat("x", 80), PHP_EOL; }"#,
            ]),
            &"x".repeat(80),
            CLOSED_READER_DEADLINE,
        ),
    );

    report.record(
        "php -d",
        stdout(Command::new(&php).args(["-d", "precision=5", "-r", "echo 1/3;"]))
            .and_then(|printed| ensure_output(printed, "0.33333")),
    );
    let linked = scratch.path().join("linked");
    report.record(
        "ripht setup --bin",
        fs::create_dir(&linked)
            .map_err(Into::into)
            .and_then(|()| stdout(Command::new(&ripht).args(["setup", "--bin"]).arg(&linked)))
            .and_then(|_| stdout(Command::new(linked.join("php")).args(["-r", echo_version])))
            .and_then(|printed| ensure_output(printed, pin)),
    );
    // `ripht use` unpacks a downloaded tarball through the same path, as the
    // user running it, who on a CI runner is not root.
    let added = scratch.path().join("added");
    report.record(
        "ripht add of the tarball",
        fs::create_dir(&added)
            .map_err(Into::into)
            .and_then(|()| release_tarball(&args.dist))
            .and_then(|tarball| Ok(fs::canonicalize(tarball)?))
            .and_then(|tarball| stdout(clean_cli(&ripht, &added).arg("add").arg(tarball))),
    );
    let versioned = scratch.path().join(format!("php{}", php_branch(pin)));
    report.record(
        "a php<branch> name",
        std::os::unix::fs::symlink(&ripht, &versioned)
            .map_err(Into::into)
            .and_then(|()| stdout(Command::new(&versioned).args(["-r", echo_version])))
            .and_then(|printed| ensure_output(printed, pin)),
    );
    let required = std::env::var("RIPHT_REQUIRE_TOOLS").unwrap_or_default();
    report.record_tool(
        "Composer @php",
        "composer",
        args.composer.as_deref(),
        &required,
        |composer| composer_runs_php(&php, composer, scratch.path()),
    );
    report.record(
        "ripht composer",
        ripht_composer_runs_php(&ripht, scratch.path(), pin),
    );
    report.record_tool(
        "PHPUnit separate processes",
        "phpunit",
        args.phpunit.as_deref(),
        &required,
        |phpunit| phpunit_runs_separate_processes(&php, phpunit, scratch.path()),
    );

    let fixture = scratch.path().join("iconv_round_trip.php");
    report.record(
        "iconv round trips",
        fs::write(&fixture, ICONV_ROUND_TRIP)
            .map_err(Into::into)
            .and_then(|()| stdout(Command::new(&php).arg(&fixture)))
            .and_then(|printed| all_pass(&printed)),
    );
    report.record("system iconv", system_iconv(&php, &ripht));
    report.record("platform floor", platform_floor(&ripht));
    report.record(
        "clean install, runtime selection, doctor, HTTP and application packaging",
        onboarding(&root, scratch.path(), pin),
    );

    let result = report.finish();
    let cleanup = make_scratch_writable(scratch.path()).and_then(|()| scratch.close());
    result?;
    cleanup?;
    Ok(())
}

fn make_scratch_writable(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let permissions = directory.metadata()?.permissions().mode();
    if permissions & 0o200 == 0 {
        fs::set_permissions(directory, fs::Permissions::from_mode(permissions | 0o200))?;
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_scratch_writable(&entry.path())?;
        }
    }
    Ok(())
}

fn onboarding(root: &Path, scratch: &Path, pin: &str) -> DynResult<String> {
    let home = scratch.join("home");
    fs::create_dir(&home)?;

    let ripht = root.join("bin/ripht");
    let runtime = root.join("runtime");
    run_onboarding(&ripht, &runtime, &home, pin)
}

fn run_onboarding(ripht: &Path, runtime: &Path, home: &Path, pin: &str) -> DynResult<String> {
    let help = stdout(clean_cli(ripht, home).arg("--help"))?;
    if !help.contains("serve") || !help.contains("builds") {
        return Err(io::Error::other("ripht --help does not list serve and builds").into());
    }

    let app = home.join("app");
    let public = app.join("public");
    fs::create_dir_all(&public)?;

    let entry = public.join("index.php");
    fs::write(
        &entry,
        r#"<?php
$opcache = opcache_get_status(false);
$jit_compiled = $opcache !== false && isset($opcache['jit']);
$jit_off = $opcache !== false && ($opcache['jit']['enabled'] ?? null) === false;
echo 'ripht-ready|', PHP_VERSION, '|', (int) $jit_compiled, '|', (int) $jit_off;
"#,
    )?;

    let expected = format!("ripht-ready|{pin}|1|1");
    ensure_output(
        stdout(
            clean_cli(ripht, home)
                .args(["run", "-d", "opcache.enable_cli=1"])
                .arg(&entry),
        )?,
        &expected,
    )?;

    readonly_php(ripht, home, pin)?;
    let available = stdout(clean_cli(ripht, home).args(["use", "--json"]))?;
    let reply: Value = serde_json::from_str(&available)?;
    if reply["data"]["source"] != "builtin" || !reply["data"]["default"].is_null() {
        return Err(
            io::Error::other(format!("ripht use reported an unexpected default: {reply}")).into(),
        );
    }

    ensure_http_serves(ripht, home, &app, &expected)?;
    let active = stdout(clean_cli(ripht, home).args(["use", "--json"]))?;
    let reply: Value = serde_json::from_str(&active)?;
    if reply["data"]["source"] != "global"
        || reply["data"]["default"] != pin
        || reply["data"]["version"] != pin
    {
        return Err(
            io::Error::other(format!("first use did not select PHP {pin}: {reply}")).into(),
        );
    }
    ensure_runtime_profile(ripht, runtime, home, &app, pin)?;

    let archive = home.join("app.tar");
    stdout(
        clean_cli(ripht, home)
            .current_dir(app)
            .args(["app", "pack", ".", "--output"])
            .arg(&archive),
    )?;
    if !archive.is_file() {
        return Err(io::Error::other("ripht app pack did not create an archive").into());
    }

    Ok(format!(
        "PHP {pin}, HTTP 200, graceful shutdown and application archive"
    ))
}

fn readonly_php(ripht: &Path, home: &Path, pin: &str) -> DynResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let readonly = home.join("readonly");
    fs::create_dir(&readonly)?;
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o500))?;
    let result = stdout(clean_cli(ripht, &readonly).args(["run", "-n", "-r", "echo PHP_VERSION;"]));
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o700))?;
    ensure_output(result?, pin)?;
    if readonly.join(".ripht").exists() {
        return Err(io::Error::other("ripht run created files in a read-only HOME").into());
    }
    Ok(())
}

fn ensure_runtime_profile(
    ripht: &Path,
    runtime: &Path,
    home: &Path,
    app: &Path,
    pin: &str,
) -> DynResult<()> {
    let profile =
        RuntimeProfile::from_json(&fs::read_to_string(runtime.join("ripht-runtime.json"))?)?;
    let printed = stdout(clean_cli(ripht, home).args(["ext", "list", "--json"]))?;
    let reply: Value = serde_json::from_str(&printed)?;
    if reply["data"]["extensions"] != serde_json::to_value(profile.extensions())? {
        return Err(
            io::Error::other(format!("ext list does not match the release: {reply}")).into(),
        );
    }

    let printed = stdout(clean_cli(ripht, home).args(["doctor", "--json"]).arg(app))?;
    let reply: Value = serde_json::from_str(&printed)?;
    let data = &reply["data"];
    if data["profile"]["php_version"] != pin
        || data["worker_startup"] != "ok"
        || data["application_probe"]["status"] != 200
    {
        return Err(io::Error::other(format!(
            "doctor did not confirm PHP {pin} and HTTP 200: {reply}"
        ))
        .into());
    }

    Ok(())
}

/// Kills the server when a check returns before stopping it.
pub(crate) struct ServerProcess(pub(crate) Child);

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ensure_http_serves(ripht: &Path, home: &Path, app: &Path, expected: &str) -> DynResult<()> {
    let log = home.join("serve.log");
    let mut server = ServerProcess(
        clean_cli(ripht, home)
            .args(["serve", "--log-format", "json", "--address", "127.0.0.1:0"])
            .args(["--workers", "1"])
            .arg(app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .spawn()?,
    );

    let response = read_http(&mut server.0, &log, expected);
    let shutdown = stop_server("ripht serve", &mut server.0, "TERM");
    response?;
    shutdown?;

    Ok(())
}

fn read_http(server: &mut Child, log: &Path, expected: &str) -> DynResult<()> {
    let deadline = Instant::now() + FIRST_SERVE_DEADLINE;
    let address = loop {
        let contents = fs::read_to_string(log)?;
        if let Some(address) = contents.lines().find_map(ready_address) {
            break address;
        }
        if let Some(status) = server.try_wait()? {
            return Err(io::Error::other(format!(
                "ripht serve exited with {status} before becoming ready:\n{contents}"
            ))
            .into());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "ripht serve was not ready after {FIRST_SERVE_DEADLINE:?}:\n{contents}"
            ))
            .into());
        }
        thread::sleep(Duration::from_millis(20));
    };

    let mut stream = TcpStream::connect_timeout(&address, REQUEST_DEADLINE)?;
    stream.set_read_timeout(Some(REQUEST_DEADLINE))?;
    stream.set_write_timeout(Some(REQUEST_DEADLINE))?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;

    let mut response = String::new();
    stream.take(64 * 1024).read_to_string(&mut response)?;

    if !response.starts_with("HTTP/1.1 200 OK\r\n") || !response.ends_with(expected) {
        return Err(io::Error::other(format!(
            "ripht serve did not return HTTP 200 with {expected:?}: {response:?}"
        ))
        .into());
    }

    Ok(())
}

fn ready_address(line: &str) -> Option<SocketAddr> {
    let event: Value = serde_json::from_str(line).ok()?;
    if event["event"] != "server.ready" {
        return None;
    }

    let address: SocketAddr = event["address"].as_str()?.parse().ok()?;
    address.ip().is_loopback().then_some(address)
}

/// Sends `signal` to the server `name`, which must still be running and then exit with success.
pub(crate) fn stop_server(name: &str, server: &mut Child, signal: &str) -> DynResult<()> {
    if let Some(status) = server.try_wait()? {
        return Err(
            io::Error::other(format!("{name} exited with {status} before SIG{signal}")).into(),
        );
    }

    let sent = Command::new("kill")
        .args([&format!("-{signal}"), &server.id().to_string()])
        .status()?;
    if !sent.success() {
        return Err(io::Error::other(format!("SIG{signal} to {name} failed with {sent}")).into());
    }

    match exit_before(server, Instant::now() + SERVER_DEADLINE)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => {
            Err(io::Error::other(format!("{name} exited with {status} after SIG{signal}")).into())
        }
        None => Err(io::Error::other(format!("{name} did not shut down after SIG{signal}")).into()),
    }
}

fn clean_cli(ripht: &Path, home: &Path) -> Command {
    let mut command = Command::new(ripht);
    command.env_clear().env("HOME", home).current_dir(home);

    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }

    command
}

fn ensure_checksums(dist: &Path) -> DynResult<String> {
    let sums = fs::read_to_string(dist.join("SHA256SUMS"))?;
    let mut listed = Vec::new();
    for line in sums.lines() {
        let (digest, name) = line
            .split_once("  ")
            .ok_or_else(|| io::Error::other(format!("SHA256SUMS line {line:?} is malformed")))?;
        let actual = format!("{:x}", Sha256::digest(fs::read(dist.join(name))?));
        if actual != digest {
            return Err(
                io::Error::other(format!("{name} has sha256 {actual}, not {digest}")).into(),
            );
        }
        listed.push(name.to_string());
    }
    for entry in fs::read_dir(dist)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name != "SHA256SUMS" && !listed.contains(&name) {
            return Err(io::Error::other(format!("SHA256SUMS does not list {name}")).into());
        }
    }
    Ok(format!("{} files", listed.len()))
}

/// The one `ripht-*.tar.gz` in `dist`.
fn release_tarball(dist: &Path) -> DynResult<PathBuf> {
    let mut tarballs = fs::read_dir(dist)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    tarballs.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("ripht-") && name.ends_with(".tar.gz"))
    });
    let [tarball] = tarballs.as_slice() else {
        return Err(io::Error::other(format!(
            "{} holds {} ripht tarballs, not one",
            dist.display(),
            tarballs.len()
        ))
        .into());
    };
    Ok(tarball.clone())
}

/// Extracts the one `ripht-*.tar.gz` in `dist` into `destination` and returns
/// the directory it holds.
fn extract(dist: &Path, destination: &Path) -> DynResult<PathBuf> {
    let tarball = release_tarball(dist)?;
    fs::create_dir_all(destination)?;
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&tarball)?))
        .unpack(destination)?;
    let mut roots = fs::read_dir(destination)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    match roots.pop() {
        Some(root) if roots.is_empty() && root.is_dir() => Ok(root),
        _ => {
            Err(io::Error::other(format!("{} holds no single directory", tarball.display())).into())
        }
    }
}

/// `command`'s stdout once it exits successfully with stdin closed.
pub(crate) fn stdout(command: &mut Command) -> DynResult<String> {
    let output = command.stdin(Stdio::null()).output()?;
    if !output.status.success() {
        let mut detail = String::from_utf8_lossy(&output.stderr);
        if detail.trim().is_empty() {
            detail = String::from_utf8_lossy(&output.stdout);
        }

        return Err(io::Error::other(format!(
            "{command:?} exited with {}: {}",
            output.status,
            detail.trim(),
        ))
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Passes when the extensions the probe found missing, one space-separated line,
/// are none.
fn all_loaded(missing: String) -> DynResult<String> {
    if missing.is_empty() {
        return Ok("loaded".to_string());
    }
    Err(io::Error::other(format!("not loaded: {missing}")).into())
}

fn ensure_output(printed: String, expected: &str) -> DynResult<String> {
    if printed == expected {
        return Ok(printed);
    }
    Err(io::Error::other(format!("printed {printed:?}, not {expected:?}")).into())
}

/// The NOTICE names the PHP version, cites only files the tarball holds, and
/// states what the shipped license texts ask for: each acknowledgment they
/// quote, the statement each license `SUMMARY.json` names requires, and for
/// each LGPL part its released source and the relink offer.
fn ensure_notice(root: &Path, dist: &Path, pin: &str) -> DynResult<String> {
    let notice = fs::read_to_string(root.join("NOTICE"))?;
    let licenses = regular_files(&root.join("THIRD-PARTY/php"))?;
    let summary: Value =
        serde_json::from_slice(&fs::read(root.join("THIRD-PARTY/php/SUMMARY.json"))?)?;
    let acknowledgments = acknowledgments(&licenses);
    if !acknowledgments
        .iter()
        .any(|acknowledgment| acknowledgment.starts_with(PHP_ACKNOWLEDGMENT))
    {
        return Err(
            io::Error::other("THIRD-PARTY/php quotes no PHP License acknowledgment").into(),
        );
    }
    let freetype_licensed = summary["artifacts"]
        .as_object()
        .is_some_and(|artifacts| artifacts.values().any(|entry| entry["license"] == "FTL"));
    if freetype_licensed && !licenses.iter().any(|(file, _)| file.ends_with("+FTL.TXT")) {
        return Err(io::Error::other(
            "a library is under the FreeType License, but THIRD-PARTY/php holds no FTL.TXT",
        )
        .into());
    }
    let lgpl_parts = licenses
        .iter()
        .filter(|(file, bytes)| file.contains('+') && is_lgpl(bytes))
        .map(|(file, _)| file.as_str())
        .collect::<Vec<_>>();

    let mut required = vec![format!("PHP {pin} ")];
    required.extend(acknowledgments);
    required.extend(
        required_statements(&summary)
            .into_iter()
            .map(str::to_string),
    );
    if !lgpl_parts.is_empty() {
        required.push(RELINK_OFFER.to_string());
    }
    let missing = required
        .iter()
        .filter(|text| !notice.contains(text.as_str()))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(io::Error::other(format!("NOTICE lacks {missing:?}")).into());
    }
    for part in &lgpl_parts {
        let cited = format!("(THIRD-PARTY/php/{part}): ");
        let source = notice
            .lines()
            .find_map(|line| line.split_once(&cited).map(|(_, source)| source.trim()))
            .ok_or_else(|| io::Error::other(format!("NOTICE names no source for {part}")))?;
        if !dist.join(source).is_file() {
            return Err(io::Error::other(format!(
                "NOTICE names {source} as {part}'s source, which is not released"
            ))
            .into());
        }
    }
    let cited = cited_paths(&notice);
    if let Some(absent) = cited.iter().find(|path| !root.join(path).exists()) {
        return Err(
            io::Error::other(format!("NOTICE cites {absent}, which the tarball lacks")).into(),
        );
    }
    Ok(format!(
        "{} required texts, {} LGPL sources, {} cited paths",
        required.len(),
        lgpl_parts.len(),
        cited.len()
    ))
}

/// The tarball paths `notice` cites: its words that start with one of
/// [`CITED_PATHS`], without surrounding punctuation.
fn cited_paths(notice: &str) -> BTreeSet<&str> {
    notice
        .split_whitespace()
        .map(|word| word.trim_matches(|character: char| "\"(),.:;".contains(character)))
        .filter(|word| CITED_PATHS.iter().any(|prefix| word.starts_with(prefix)))
        .collect()
}

/// Runs `command` with stdout piped, reads one line and closes the pipe: the
/// writer must have written `line`, then exit with status 255, as php-cli
/// does, within `deadline` of its start.
fn closed_reader(command: &mut Command, line: &str, deadline: Duration) -> DynResult<String> {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let pipe = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    // The pipe closes when the reader drops it, after one line.
    thread::spawn(move || {
        let mut first = String::new();
        let read = BufReader::new(pipe).read_line(&mut first).map(|_| first);
        let _ = sender.send(read);
    });
    let read = receiver.recv_timeout(deadline);
    let Some(status) = exit_before(&mut child, started + deadline)? else {
        return Err(
            io::Error::other(format!("still running {deadline:?} after it started")).into(),
        );
    };
    let first = read.unwrap_or_else(|_| Ok(String::new()))?;
    let first = first.strip_suffix('\n').unwrap_or(&first);
    if first.is_empty() {
        return Err(io::Error::other(format!("wrote no line before it {}", exited(status))).into());
    }
    if first != line {
        return Err(io::Error::other(format!("wrote {first:?}, not {line:?}")).into());
    }
    if status.code() == Some(255) {
        return Ok(exited(status));
    }
    Err(io::Error::other(format!("{}, not with status 255", exited(status))).into())
}

/// `child`'s exit status once it exits before `deadline`; past it, `child` is
/// killed and reaped, and there is none.
pub(crate) fn exit_before(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn exited(status: ExitStatus) -> String {
    format!("exited with {status}")
}

/// `PHP_BINARY` runs `php` again: the child prints the pinned version and
/// names `php`, the path it was run as.
fn php_binary_runs_php(php: &Path, pin: &str) -> DynResult<String> {
    let printed = stdout(Command::new(php).args([
        "-r",
        r#"passthru(escapeshellarg(PHP_BINARY) . " -r " . escapeshellarg('echo PHP_VERSION, "|", PHP_BINARY;'), $status); exit($status);"#,
    ]))?;
    ensure_output(printed, &format!("{pin}|{}", php.display()))
}

/// Composer runs an `@php` script through `PHP_BINARY`, so on `php` as php-cli.
fn composer_runs_php(php: &Path, composer: &Path, scratch: &Path) -> DynResult<String> {
    let project = scratch.join("composer-project");
    fs::create_dir(&project)?;
    fs::write(
        project.join("composer.json"),
        r#"{"scripts": {"probe": "@php -r \"echo PHP_BINARY, '|', PHP_SAPI;\""}}"#,
    )?;
    let printed = stdout(
        Command::new(php)
            .arg(composer)
            .args(["run-script", "probe", "--no-interaction"])
            .env("COMPOSER_HOME", scratch.join("composer-home"))
            .env("COMPOSER_NO_AUDIT", "1")
            .env("COMPOSER_ALLOW_SUPERUSER", "1")
            .current_dir(&project),
    )?;
    ensure_output(printed, &format!("{}|cli", php.display()))
}

/// `ripht composer` runs the Composer in the tarball, and its scripts on the tarball's PHP.
fn ripht_composer_runs_php(ripht: &Path, scratch: &Path, pin: &str) -> DynResult<String> {
    let home = scratch.join("ripht-composer");
    fs::create_dir(&home)?;
    fs::write(
        home.join("composer.json"),
        r#"{"scripts": {"probe": "@php -r \"echo PHP_VERSION, '|', PHP_SAPI;\""}}"#,
    )?;
    let printed = stdout(
        clean_cli(ripht, &home)
            .args(["composer", "run-script", "probe", "--no-interaction"])
            .env("COMPOSER_ALLOW_SUPERUSER", "1"),
    )?;
    ensure_output(printed, &format!("{pin}|cli"))
}

/// PHPUnit runs `#[RunInSeparateProcess]` tests through `PHP_BINARY`.
fn phpunit_runs_separate_processes(
    php: &Path,
    phpunit: &Path,
    scratch: &Path,
) -> DynResult<String> {
    let project = scratch.join("phpunit-project");
    fs::create_dir(&project)?;
    fs::write(project.join("SeparateTest.php"), SEPARATE_PROCESS_TEST)?;
    let printed = stdout(
        Command::new(php)
            .arg(phpunit)
            .args([
                "--no-configuration",
                "--do-not-cache-result",
                "SeparateTest.php",
            ])
            .env("RIPHT_EXPECTED_BINARY", php)
            .current_dir(&project),
    )?;
    if printed.contains("OK (2 tests, ") {
        return Ok("2 tests passed".to_string());
    }
    Err(io::Error::other(format!("PHPUnit reported:\n{printed}")).into())
}

/// Every line the fixture printed is a `PASS`.
fn all_pass(printed: &str) -> DynResult<String> {
    let lines = printed.lines().collect::<Vec<_>>();
    if !lines.is_empty() && lines.iter().all(|line| line.starts_with("PASS ")) {
        return Ok(format!("{} passed", lines.len()));
    }
    Err(io::Error::other(format!("the fixture printed:\n{printed}")).into())
}

/// `ripht` converts through the platform's iconv: macOS's libiconv, or
/// glibc's.
fn system_iconv(php: &Path, ripht: &Path) -> DynResult<String> {
    if cfg!(target_os = "macos") {
        let libraries = stdout(Command::new("otool").arg("-L").arg(ripht))?;
        if libraries.contains(MACOS_SYSTEM_ICONV) {
            return Ok(format!("links {MACOS_SYSTEM_ICONV}"));
        }
        return Err(io::Error::other(format!("otool -L lists no {MACOS_SYSTEM_ICONV}")).into());
    }
    let symbols = stdout(
        Command::new("nm")
            .args(["-D", "--undefined-only"])
            .arg(ripht),
    )?;
    let implementation = stdout(Command::new(php).args(["-r", "echo ICONV_IMPL;"]))?;
    glibc_iconv(&symbols, implementation)
}

/// `nm -D --undefined-only` lists `iconv_open` and PHP names glibc's iconv.
fn glibc_iconv(symbols: &str, implementation: String) -> DynResult<String> {
    if !imports(symbols, "iconv_open") {
        return Err(io::Error::other("nm -D lists no undefined iconv_open").into());
    }
    ensure_output(implementation, "glibc").map(|_| "imports glibc's iconv_open".to_string())
}

/// Whether `nm -D --undefined-only` output names `symbol`, with or without
/// its version.
fn imports(symbols: &str, symbol: &str) -> bool {
    symbols.lines().any(|line| {
        line.split_whitespace()
            .last()
            .is_some_and(|name| name.split('@').next() == Some(symbol))
    })
}

/// The oldest OS release `ripht` runs on is the declared one: its macOS
/// `minos` is the workspace's `MACOSX_DEPLOYMENT_TARGET`, or the newest glibc
/// symbol version it imports is at most [`GLIBC_FLOOR`].
fn platform_floor(ripht: &Path) -> DynResult<String> {
    if cfg!(target_os = "macos") {
        let config = fs::read_to_string(workspace_root()?.join(".cargo/config.toml"))?;
        let commands = stdout(Command::new("otool").arg("-l").arg(ripht))?;
        return macos_floor(&commands, &deployment_target(&config)?);
    }
    let symbols = stdout(Command::new("objdump").arg("-T").arg(ripht))?;
    glibc_floor(&symbols, GLIBC_FLOOR)
}

/// The `MACOSX_DEPLOYMENT_TARGET` a `.cargo/config.toml` sets in `[env]`,
/// as a plain string or a table's `value`.
fn deployment_target(config: &str) -> DynResult<String> {
    let document = config.parse::<toml_edit::DocumentMut>()?;
    let entry = document
        .get("env")
        .and_then(|env| env.get("MACOSX_DEPLOYMENT_TARGET"))
        .ok_or_else(|| io::Error::other("[env] sets no MACOSX_DEPLOYMENT_TARGET"))?;
    entry
        .get("value")
        .unwrap_or(entry)
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| io::Error::other("MACOSX_DEPLOYMENT_TARGET is not a string").into())
}

/// The `minos` in `otool -l` output equals the deployment `target`.
fn macos_floor(commands: &str, target: &str) -> DynResult<String> {
    let minos = minimum_macos(commands)
        .ok_or_else(|| io::Error::other("otool -l shows no LC_BUILD_VERSION minos"))?;
    if minos == target {
        return Ok(format!("macOS {minos}"));
    }
    Err(io::Error::other(format!(
        "requires macOS {minos}, not the deployment target {target}"
    ))
    .into())
}

/// The `minos` of the `LC_BUILD_VERSION` load command in `otool -l` output.
fn minimum_macos(commands: &str) -> Option<&str> {
    commands
        .split("Load command")
        .find(|command| command.contains("cmd LC_BUILD_VERSION"))?
        .lines()
        .find_map(|line| line.trim().strip_prefix("minos "))
        .map(str::trim)
}

/// The newest `GLIBC_x.y[.z]` version in `objdump -T` output is at most
/// `floor`.
fn glibc_floor(symbols: &str, floor: [u32; 2]) -> DynResult<String> {
    let (parts, version) = newest_glibc(symbols)
        .ok_or_else(|| io::Error::other("objdump -T shows no GLIBC_ symbol version"))?;
    if parts.as_slice() <= floor.as_slice() {
        return Ok(format!("glibc {version}"));
    }
    Err(io::Error::other(format!(
        "requires glibc {version}, newer than the supported glibc {}.{}",
        floor[0], floor[1]
    ))
    .into())
}

/// The newest `GLIBC_x.y[.z]` version in `objdump -T` output, parsed and as
/// written.
fn newest_glibc(symbols: &str) -> Option<(Vec<u32>, String)> {
    symbols
        .split("GLIBC_")
        .skip(1)
        .filter_map(|rest| {
            let version = rest
                .split(|character: char| !character.is_ascii_digit() && character != '.')
                .next()?
                .trim_end_matches('.');
            let parts = version
                .split('.')
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            Some((parts, version.to_string()))
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_closed_reader_requires_the_line_then_status_255() {
        let line = "x".repeat(80);
        let deadline = Duration::from_secs(10);
        assert_eq!(
            closed_reader(
                &mut shell(&format!("echo {line}; exit 255")),
                &line,
                deadline
            )
            .unwrap(),
            "exited with exit status: 255"
        );
        for (script, expected) in [
            (format!("yes {line}"), "not with status 255".to_string()),
            (
                format!("echo {line}; exit 0"),
                "not with status 255".to_string(),
            ),
            ("exit 255".to_string(), "wrote no line".to_string()),
            (
                "echo short; exit 255".to_string(),
                format!("wrote \"short\", not \"{line}\""),
            ),
        ] {
            let error = closed_reader(&mut shell(&script), &line, deadline)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&expected), "{script}: {error}");
        }
    }

    #[test]
    fn a_writer_that_outlives_its_deadline_is_killed() {
        for script in ["echo line; exec sleep 30", "exec sleep 30"] {
            let started = Instant::now();
            let error = closed_reader(&mut shell(script), "line", Duration::from_millis(200))
                .unwrap_err()
                .to_string();
            assert!(error.contains("still running"), "{script}: {error}");
            assert!(started.elapsed() < Duration::from_secs(5), "{script}");
        }
    }

    #[test]
    fn a_child_is_reaped_or_killed_at_its_deadline() {
        let mut quick = shell("exit 3").spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(
            exit_before(&mut quick, deadline).unwrap().unwrap().code(),
            Some(3)
        );

        let mut slow = shell("exec sleep 30").spawn().unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(100);
        assert!(exit_before(&mut slow, deadline).unwrap().is_none());
        assert!(slow.try_wait().unwrap().is_some());
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn a_server_that_ends_before_the_signal_is_an_error() {
        for code in [0, 7] {
            let mut server = shell(&format!("exit {code}")).spawn().unwrap();
            server.wait().unwrap();

            let error = stop_server("it", &mut server, "TERM")
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                format!("it exited with exit status: {code} before SIGTERM")
            );
        }
    }

    #[test]
    fn sums_must_match_and_list_every_file() {
        let dist = tempfile::tempdir().unwrap();
        fs::write(dist.path().join("a.tar.gz"), "a").unwrap();
        fs::write(
            dist.path().join("SHA256SUMS"),
            format!("{:x}  a.tar.gz\n", Sha256::digest("a")),
        )
        .unwrap();
        assert_eq!(ensure_checksums(dist.path()).unwrap(), "1 files");

        fs::write(dist.path().join("b.tar.xz"), "b").unwrap();
        let error = ensure_checksums(dist.path()).unwrap_err().to_string();
        assert!(error.contains("does not list b.tar.xz"), "{error}");

        fs::remove_file(dist.path().join("b.tar.xz")).unwrap();
        fs::write(dist.path().join("a.tar.gz"), "changed").unwrap();
        let error = ensure_checksums(dist.path()).unwrap_err().to_string();
        assert!(error.contains("a.tar.gz has sha256"), "{error}");

        fs::write(dist.path().join("SHA256SUMS"), "malformed\n").unwrap();
        assert!(ensure_checksums(dist.path()).is_err());
    }

    /// A gzip-compressed tar holding `terms` at each of `paths`.
    fn tarball(paths: &[&str]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for path in paths {
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, path, "terms".as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn a_tarball_must_hold_one_directory() {
        for paths in [&["ripht-1/NOTICE", "ripht-2/NOTICE"][..], &["NOTICE"]] {
            let dist = tempfile::tempdir().unwrap();
            fs::write(dist.path().join("ripht-1.tar.gz"), tarball(paths)).unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let error = extract(dist.path(), &scratch.path().join("release"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("holds no single directory"),
                "{paths:?}: {error}"
            );
        }
    }

    #[test]
    fn a_report_fails_once_any_check_fails() {
        let mut report = Report::default();
        report.record("passing", Ok("fine".to_string()));
        assert_eq!(report.failures, 0);
        report.record("failing", Err("broken".into()));
        report.record("failing again", Err("broken".into()));
        assert_eq!(report.failures, 2);
        let error = report.finish().unwrap_err().to_string();
        assert_eq!(error, "2 release checks failed");
        assert!(Report::default().finish().is_ok());
    }

    #[test]
    fn a_missing_extension_is_named() {
        assert!(all_loaded(String::new()).is_ok());
        let error = all_loaded("pgsql".to_string()).unwrap_err().to_string();
        assert_eq!(error, "not loaded: pgsql");
    }

    #[test]
    fn glibc_s_iconv_is_imported_and_named() {
        let symbols = "                 U iconv_open@GLIBC_2.2.5\n";
        assert_eq!(
            glibc_iconv(symbols, "glibc".to_string()).unwrap(),
            "imports glibc's iconv_open"
        );
        assert!(glibc_iconv(symbols, "libiconv".to_string()).is_err());
        let error = glibc_iconv("                 U libiconv_open\n", "glibc".to_string())
            .unwrap_err()
            .to_string();
        assert!(error.contains("iconv_open"), "{error}");
    }

    #[test]
    fn the_one_ripht_tarball_is_extracted_to_its_root() {
        let dist = tempfile::tempdir().unwrap();
        let bytes = tarball(&["ripht-1/NOTICE"]);
        fs::write(
            dist.path().join("ripht-1-php8.5.12-macos-arm64.tar.gz"),
            &bytes,
        )
        .unwrap();
        fs::write(dist.path().join("php-8.5.12.tar.xz"), "source").unwrap();
        fs::write(dist.path().join("other.tar.gz"), "other").unwrap();
        fs::write(dist.path().join("ripht-1-source.tar.xz"), "source").unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let root = extract(dist.path(), &scratch.path().join("release")).unwrap();
        assert_eq!(root.file_name().unwrap(), "ripht-1");
        assert_eq!(fs::read_to_string(root.join("NOTICE")).unwrap(), "terms");

        fs::write(
            dist.path().join("ripht-2-php8.5.12-macos-arm64.tar.gz"),
            &bytes,
        )
        .unwrap();
        assert!(extract(dist.path(), &scratch.path().join("again")).is_err());
    }

    const IJG: &str = "This software is based in part on the work of the Independent JPEG Group.";
    const PHP_SOFTWARE: &str =
        "This product includes PHP software, freely available from <http://www.php.net/software/>";
    const LGPL_PART: &str = "php-src+ext+bcmath+libbcmath+LICENSE";

    /// An extracted tarball whose NOTICE states everything its texts ask
    /// for, and the dist directory holding its released source.
    fn released() -> (tempfile::TempDir, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let php = root.path().join("THIRD-PARTY/php");
        fs::create_dir_all(&php).unwrap();
        fs::write(
            php.join("SUMMARY.json"),
            r#"{"artifacts": {"libjpeg": {"license": "IJG"}}}"#,
        )
        .unwrap();
        fs::write(
            php.join("php-src+LICENSE"),
            "\"This product includes PHP software, freely available from\n     <http://www.php.net/software/>\".\n",
        )
        .unwrap();
        fs::write(php.join(LGPL_PART), "GNU LESSER GENERAL PUBLIC LICENSE").unwrap();
        fs::write(root.path().join("LICENSE-PHP"), "terms").unwrap();
        fs::write(
            root.path().join("NOTICE"),
            format!(
                "LICENSE-PHP holds the terms.\nbin/ripht links PHP 8.5.12 and more, in THIRD-PARTY/php.\n\n  \"{IJG}\"\n\n  \"{PHP_SOFTWARE}\"\n\n  php-src ext/bcmath/libbcmath (THIRD-PARTY/php/{LGPL_PART}): php-8.5.12.tar.xz\n\n{RELINK_OFFER}, build it.\n"
            ),
        )
        .unwrap();
        fs::create_dir(root.path().join("bin")).unwrap();
        fs::write(root.path().join("bin/ripht"), "binary").unwrap();
        let dist = tempfile::tempdir().unwrap();
        fs::write(dist.path().join("php-8.5.12.tar.xz"), "source").unwrap();
        (root, dist)
    }

    fn notice_error(root: &Path, dist: &Path, pin: &str) -> String {
        ensure_notice(root, dist, pin).unwrap_err().to_string()
    }

    fn edit_notice(root: &Path, from: &str, to: &str) {
        let notice = fs::read_to_string(root.join("NOTICE")).unwrap();
        assert!(notice.contains(from), "{from}");
        fs::write(root.join("NOTICE"), notice.replace(from, to)).unwrap();
    }

    #[test]
    fn a_complete_notice_passes() {
        let (root, dist) = released();
        assert_eq!(
            ensure_notice(root.path(), dist.path(), "8.5.12").unwrap(),
            "4 required texts, 1 LGPL sources, 4 cited paths"
        );
    }

    #[test]
    fn the_notice_must_name_the_whole_pin() {
        let (root, dist) = released();
        for pin in ["8.4.27", "8.5.1"] {
            let error = notice_error(root.path(), dist.path(), pin);
            assert!(error.contains(&format!("PHP {pin} ")), "{error}");
        }
    }

    #[test]
    fn the_notice_must_quote_each_shipped_acknowledgment_and_statement() {
        for (dropped, named) in [
            (PHP_SOFTWARE, "This product includes PHP software"),
            (IJG, "Independent JPEG Group"),
            (RELINK_OFFER, RELINK_OFFER),
        ] {
            let (root, dist) = released();
            edit_notice(root.path(), dropped, "");
            let error = notice_error(root.path(), dist.path(), "8.5.12");
            assert!(error.contains(named), "{error}");
        }

        let (root, dist) = released();
        let php = root.path().join("THIRD-PARTY/php");
        fs::write(
            php.join("php-src+Zend+LICENSE"),
            "\"This product includes the Zend Engine, freely available at\n     http://www.zend.com\"",
        )
        .unwrap();
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(
            error.contains(
                "This product includes the Zend Engine, freely available at http://www.zend.com"
            ),
            "{error}"
        );
    }

    #[test]
    fn the_shipped_texts_must_carry_the_php_acknowledgment() {
        let (root, dist) = released();
        fs::remove_file(root.path().join("THIRD-PARTY/php/php-src+LICENSE")).unwrap();
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("no PHP License acknowledgment"), "{error}");
    }

    #[test]
    fn a_freetype_library_needs_its_ftl_text() {
        let (root, dist) = released();
        let php = root.path().join("THIRD-PARTY/php");
        fs::write(
            php.join("SUMMARY.json"),
            r#"{"artifacts": {"freetype": {"license": "FTL"}}}"#,
        )
        .unwrap();
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("FTL.TXT"), "{error}");

        fs::write(php.join("freetype+docs+FTL.TXT"), "terms").unwrap();
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("FreeType Team"), "{error}");
    }

    #[test]
    fn each_lgpl_part_names_a_released_source() {
        let (root, dist) = released();
        edit_notice(root.path(), LGPL_PART, "php-src+other");
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("names no source for"), "{error}");

        let (root, dist) = released();
        fs::remove_file(dist.path().join("php-8.5.12.tar.xz")).unwrap();
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("php-8.5.12.tar.xz as"), "{error}");

        let (root, dist) = released();
        let php = root.path().join("THIRD-PARTY/php");
        fs::write(php.join("LICENSE-GPL"), "GNU LESSER GENERAL PUBLIC LICENSE").unwrap();
        assert!(ensure_notice(root.path(), dist.path(), "8.5.12").is_ok());
    }

    #[test]
    fn every_path_the_notice_cites_exists() {
        let (root, dist) = released();
        edit_notice(
            root.path(),
            "LICENSE-PHP holds",
            "LICENSE-PHP, LICENSE-PostgreSQL hold",
        );
        let error = notice_error(root.path(), dist.path(), "8.5.12");
        assert!(error.contains("cites LICENSE-PostgreSQL,"), "{error}");
    }

    #[test]
    fn cited_paths_lose_their_punctuation() {
        let notice = "(THIRD-PARTY/php/a+LICENSE): x\nLICENSE, LICENSE-PHP hold \"bin/ripht\" in THIRD-PARTY/rust.txt.\nsrc/LICENSE crates";
        assert_eq!(
            cited_paths(notice).into_iter().collect::<Vec<_>>(),
            [
                "LICENSE",
                "LICENSE-PHP",
                "THIRD-PARTY/php/a+LICENSE",
                "THIRD-PARTY/rust.txt",
                "bin/ripht"
            ]
        );
    }

    #[test]
    fn a_command_s_stdout_counts_only_on_success() {
        assert_eq!(stdout(&mut shell("printf 7")).unwrap(), "7");
        let error = stdout(&mut shell("echo why >&2; exit 3"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("why"), "{error}");
        assert_eq!(ensure_output("7".to_string(), "7").unwrap(), "7");
        assert!(ensure_output("8".to_string(), "7").is_err());
    }

    #[test]
    fn every_fixture_line_must_pass() {
        assert_eq!(all_pass("PASS a\nPASS b\n").unwrap(), "2 passed");
        assert!(all_pass("PASS a\nFAIL b\n").is_err());
        assert!(all_pass("PASS a\nWarning: iconv(): bad\n").is_err());
        assert!(all_pass("").is_err());
    }

    #[test]
    fn an_import_is_named_with_or_without_its_version() {
        let symbols = "                 U iconv_open@GLIBC_2.2.5\n                 U iconv\n";
        assert!(imports(symbols, "iconv_open"));
        assert!(imports(symbols, "iconv"));
        assert!(!imports(symbols, "iconv_close"));
        assert!(!imports("                 U libiconv_open\n", "iconv_open"));
    }

    #[test]
    fn the_glibc_floor_is_the_newest_symbol_version_within_the_supported_one() {
        let symbols = "\
0000 DF *UND* 0000 (GLIBC_2.2.5) memcpy
0000 DF *UND* 0000 (GLIBC_2.17) clock_gettime
0000 DF *UND* 0000 (GLIBC_2.9) pipe2
0000 DF *UND* 0000 (GLIBC_PRIVATE) __libc_x
";
        assert_eq!(glibc_floor(symbols, [2, 17]).unwrap(), "glibc 2.17");
        assert_eq!(glibc_floor(symbols, GLIBC_FLOOR).unwrap(), "glibc 2.17");
        let error = glibc_floor(symbols, [2, 16]).unwrap_err().to_string();
        assert!(
            error.contains("requires glibc 2.17, newer than the supported glibc 2.16"),
            "{error}"
        );
        let newer = "0000 DF *UND* 0000 (GLIBC_2.38) strlcpy\n";
        assert!(glibc_floor(newer, GLIBC_FLOOR).is_err());
        assert!(glibc_floor("no versions", GLIBC_FLOOR).is_err());
    }

    #[test]
    fn the_deployment_target_is_read_from_the_cargo_config() {
        let config =
            fs::read_to_string(workspace_root().unwrap().join(".cargo/config.toml")).unwrap();
        let target = deployment_target(&config).unwrap();
        assert!(
            config.contains(&format!(
                "MACOSX_DEPLOYMENT_TARGET = {{ value = \"{target}\""
            )),
            "{target}"
        );
        assert_eq!(
            deployment_target("[env]\nMACOSX_DEPLOYMENT_TARGET = \"11.0\"\n").unwrap(),
            "11.0"
        );
        assert!(deployment_target("[env]\nOTHER = \"1\"\n").is_err());
        assert!(deployment_target("[env]\nMACOSX_DEPLOYMENT_TARGET = 11\n").is_err());
    }

    #[test]
    fn the_macos_floor_is_the_build_version_minos() {
        let commands = "\
Load command 8
      cmd LC_VERSION_MIN_MACOSX
  version 10.9
Load command 9
      cmd LC_BUILD_VERSION
  cmdsize 32
 platform 1
    minos 11.0
      sdk 15.0
Load command 10
      cmd LC_SOURCE_VERSION
";
        assert_eq!(minimum_macos(commands), Some("11.0"));
        assert_eq!(minimum_macos("Load command 1\n      cmd LC_UUID\n"), None);
        assert_eq!(macos_floor(commands, "11.0").unwrap(), "macOS 11.0");
        let error = macos_floor(commands, "12.0").unwrap_err().to_string();
        assert!(
            error.contains("requires macOS 11.0, not the deployment target 12.0"),
            "{error}"
        );
        assert!(macos_floor("Load command 1\n      cmd LC_UUID\n", "11.0").is_err());
    }

    /// An executable `php` in `directory` that runs `script`.
    fn fake_php(directory: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let php = directory.join("php");
        fs::write(&php, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&php, fs::Permissions::from_mode(0o755)).unwrap();
        php
    }

    #[test]
    fn composer_must_run_the_tarball_s_php_as_php_cli() {
        let scratch = tempfile::tempdir().unwrap();
        let php = fake_php(scratch.path(), r#"printf '%s|cli' "$0""#);
        let printed = composer_runs_php(&php, Path::new("composer.phar"), scratch.path()).unwrap();
        assert_eq!(printed, format!("{}|cli", php.display()));
        for printed in ["/usr/bin/php|cli", "42", r#"$0|cgi-fcgi"#] {
            let scratch = tempfile::tempdir().unwrap();
            let php = fake_php(scratch.path(), &format!(r#"printf '%s' "{printed}""#));
            assert!(
                composer_runs_php(&php, Path::new("composer.phar"), scratch.path()).is_err(),
                "{printed}"
            );
        }
    }

    #[test]
    fn ripht_composer_must_run_a_script_on_the_pinned_php() {
        for (script, passes) in [
            (r#"[ "$1" = composer ] && printf '8.5.14|cli'"#, true),
            ("printf '8.4.29|cli'", false),
            ("exit 2", false),
        ] {
            let scratch = tempfile::tempdir().unwrap();
            let ripht = fake_php(scratch.path(), script);
            let printed = ripht_composer_runs_php(&ripht, scratch.path(), "8.5.14");
            assert_eq!(printed.is_ok(), passes, "{script}: {printed:?}");
        }
    }

    #[test]
    fn php_binary_must_run_the_pinned_php_by_its_path() {
        let scratch = tempfile::tempdir().unwrap();
        let php = fake_php(scratch.path(), r#"printf '8.5.12|%s' "$0""#);
        assert_eq!(
            php_binary_runs_php(&php, "8.5.12").unwrap(),
            format!("8.5.12|{}", php.display())
        );
        assert!(php_binary_runs_php(&php, "8.4.27").is_err());
        let php = fake_php(scratch.path(), "printf '8.5.12|/usr/bin/php'");
        assert!(php_binary_runs_php(&php, "8.5.12").is_err());
    }

    #[test]
    fn a_missing_tool_fails_only_when_required() {
        let mut report = Report::default();
        report.record_tool("Composer @php", "composer", None, "", |_| unreachable!());
        report.record_tool(
            "Composer @php",
            "composer",
            None,
            "phpunit,composerx",
            |_| unreachable!(),
        );
        assert_eq!(report.failures, 0);
        report.record_tool(
            "Composer @php",
            "composer",
            None,
            "phpunit, composer",
            |_| unreachable!(),
        );
        assert_eq!(report.failures, 1);
        report.record_tool(
            "PHPUnit",
            "phpunit",
            Some(Path::new("phpunit.phar")),
            "phpunit",
            |tool| Err(format!("ran {}", tool.display()).into()),
        );
        assert_eq!(report.failures, 2);
        report.record_tool(
            "PHPUnit",
            "phpunit",
            Some(Path::new("phpunit.phar")),
            "",
            |_| Ok("ran".to_string()),
        );
        assert_eq!(report.failures, 2);
    }
}
