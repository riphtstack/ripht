//! Checks a packaged release the way its users run it: the extracted tarball's
//! `bin/php` and `bin/ripht`, its NOTICE, its iconv, and the tools that run
//! PHP again through `PHP_BINARY`.

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::DynResult;
use super::release_package::{php_branch, required_statements};

const ICONV_ROUND_TRIP: &str =
    include_str!("../../crates/ripht-cli/tests/fixtures/iconv_round_trip.php");
const SEPARATE_PROCESS_TEST: &str =
    include_str!("../../crates/ripht-cli/tests/fixtures/phpunit/SeparateTest.php");
const CLOSED_READER_DEADLINE: Duration = Duration::from_secs(10);
const MACOS_SYSTEM_ICONV: &str = "/usr/lib/libiconv.2.dylib";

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

    fn finish(self) -> DynResult<()> {
        if self.failures == 0 {
            return Ok(());
        }
        Err(io::Error::other(format!("{} release checks failed", self.failures)).into())
    }
}

pub(crate) fn run(args: CheckRelease) -> DynResult<()> {
    let mut report = Report::default();
    report.record("SHA256SUMS", verify_sums(&args.dist));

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
        php_r(echo_version).and_then(|printed| expect(printed, pin)),
    );
    report.record(
        "session.upload_progress.enabled",
        php_r(r#"echo ini_get("session.upload_progress.enabled");"#)
            .and_then(|printed| expect(printed, "0")),
    );
    report.record(
        "extension_dir",
        fs::canonicalize(&root)
            .map_err(Into::into)
            .and_then(|root| {
                let expected = root.join("lib/php/extensions");
                php_r(r#"echo ini_get("extension_dir");"#)
                    .and_then(|printed| expect(printed, &expected.display().to_string()))
            }),
    );
    report.record(
        "PHP_BINARY runs php",
        php_r(r#"passthru(escapeshellarg(PHP_BINARY) . " -r " . escapeshellarg("echo 7;"));"#)
            .and_then(|printed| expect(printed, "7")),
    );
    report.record(
        "ripht run",
        stdout(Command::new(&ripht).args(["run", "-r", echo_version]))
            .and_then(|printed| expect(printed, pin)),
    );
    report.record("NOTICE", check_notice(&root, pin));
    report.record(
        "closed reader",
        closed_reader(
            Command::new(&php).args([
                "-r",
                r#"while (true) { echo str_repeat("x", 80), PHP_EOL; }"#,
            ]),
            CLOSED_READER_DEADLINE,
        ),
    );

    report.record(
        "php -d",
        stdout(Command::new(&php).args(["-d", "precision=5", "-r", "echo 1/3;"]))
            .and_then(|printed| expect(printed, "0.33333")),
    );
    let linked = scratch.path().join("linked");
    report.record(
        "ripht runtime link-php",
        fs::create_dir(&linked)
            .map_err(Into::into)
            .and_then(|()| {
                stdout(
                    Command::new(&ripht)
                        .args(["runtime", "link-php"])
                        .arg(&linked),
                )
            })
            .and_then(|_| stdout(Command::new(linked.join("php")).args(["-r", echo_version])))
            .and_then(|printed| expect(printed, pin)),
    );
    let versioned = scratch.path().join(format!("php{}", php_branch(pin)));
    report.record(
        "a php<branch> name",
        std::os::unix::fs::symlink(&ripht, &versioned)
            .map_err(Into::into)
            .and_then(|()| stdout(Command::new(&versioned).args(["-r", echo_version])))
            .and_then(|printed| expect(printed, pin)),
    );
    match &args.composer {
        Some(composer) => report.record(
            "Composer @php",
            composer_runs_php(&php, composer, scratch.path()),
        ),
        None => println!("skip  Composer @php: no --composer"),
    }
    match &args.phpunit {
        Some(phpunit) => report.record(
            "PHPUnit separate processes",
            phpunit_runs_separate_processes(&php, phpunit, scratch.path()),
        ),
        None => println!("skip  PHPUnit separate processes: no --phpunit"),
    }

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

    report.finish()
}

/// Every file `SHA256SUMS` lists has its digest, and it lists every file.
fn verify_sums(dist: &Path) -> DynResult<String> {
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

/// Extracts the one `ripht-*.tar.gz` in `dist` into `destination` and returns
/// the directory it holds.
fn extract(dist: &Path, destination: &Path) -> DynResult<PathBuf> {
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
    fs::create_dir_all(destination)?;
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(tarball)?))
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
fn stdout(command: &mut Command) -> DynResult<String> {
    let output = command.stdin(Stdio::null()).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{command:?} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn expect(printed: String, expected: &str) -> DynResult<String> {
    if printed == expected {
        return Ok(printed);
    }
    Err(io::Error::other(format!("printed {printed:?}, not {expected:?}")).into())
}

/// The NOTICE names the PHP version and states what each shipped license
/// requires.
fn check_notice(root: &Path, pin: &str) -> DynResult<String> {
    let notice = fs::read_to_string(root.join("NOTICE"))?;
    let summary: Value =
        serde_json::from_slice(&fs::read(root.join("THIRD-PARTY/php/SUMMARY.json"))?)?;
    let php = format!("PHP {pin}");
    let mut required = vec![php.as_str()];
    required.extend(required_statements(&summary));
    let missing = required
        .iter()
        .filter(|text| !notice.contains(*text))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(format!("{} required texts", required.len()));
    }
    Err(io::Error::other(format!("NOTICE lacks {missing:?}")).into())
}

/// Runs `command` with stdout piped, reads one line and closes the pipe: the
/// writer must then exit with status 255, as php-cli does, within `deadline`.
fn closed_reader(command: &mut Command, deadline: Duration) -> DynResult<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut line = String::new();
    let read = BufReader::new(child.stdout.take().expect("stdout is piped")).read_line(&mut line);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::other(format!(
                "still running {deadline:?} after its reader closed"
            ))
            .into());
        }
        thread::sleep(Duration::from_millis(20));
    };
    read?;
    if line.is_empty() {
        return Err(io::Error::other(format!("wrote no line before it {}", exited(status))).into());
    }
    if status.code() == Some(255) {
        return Ok(exited(status));
    }
    Err(io::Error::other(format!("{}, not with status 255", exited(status))).into())
}

fn exited(status: ExitStatus) -> String {
    format!("exited with {status}")
}

/// Composer runs an `@php` script through `PHP_BINARY`, so on `php`.
fn composer_runs_php(php: &Path, composer: &Path, scratch: &Path) -> DynResult<String> {
    let project = scratch.join("composer-project");
    fs::create_dir(&project)?;
    fs::write(
        project.join("composer.json"),
        r#"{"scripts": {"probe": "@php -r \"echo 42;\""}}"#,
    )?;
    let printed = stdout(
        Command::new(php)
            .arg(composer)
            .args(["run-script", "probe", "--no-interaction"])
            .env("COMPOSER_HOME", scratch.join("composer-home"))
            .env("COMPOSER_NO_AUDIT", "1")
            .current_dir(&project),
    )?;
    expect(printed, "42")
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
    let passed = "OK (2 tests, 2 assertions)";
    if printed.contains(passed) {
        return Ok(passed.to_string());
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
    expect(implementation, "glibc").map(|_| "imports glibc's iconv_open".to_string())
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

/// The oldest OS release `ripht` runs on: the newest glibc symbol version it
/// imports, or its macOS deployment target.
fn platform_floor(ripht: &Path) -> DynResult<String> {
    if cfg!(target_os = "macos") {
        let commands = stdout(Command::new("otool").arg("-l").arg(ripht))?;
        return minimum_macos(&commands)
            .map(|version| format!("macOS {version}"))
            .ok_or_else(|| io::Error::other("otool -l shows no LC_BUILD_VERSION minos").into());
    }
    let symbols = stdout(Command::new("objdump").arg("-T").arg(ripht))?;
    glibc_floor(&symbols)
        .map(|version| format!("glibc {version}"))
        .ok_or_else(|| io::Error::other("objdump -T shows no GLIBC_ symbol version").into())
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

/// The newest `GLIBC_x.y[.z]` version in `objdump -T` output.
fn glibc_floor(symbols: &str) -> Option<String> {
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
        .map(|(_, version)| version)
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
    fn a_closed_reader_requires_status_255() {
        let deadline = Duration::from_secs(10);
        assert_eq!(
            closed_reader(&mut shell("echo line; exit 255"), deadline).unwrap(),
            "exited with exit status: 255"
        );
        for (script, expected) in [
            ("yes", "not with status 255"),
            ("echo line; exit 0", "not with status 255"),
            ("exit 255", "wrote no line"),
        ] {
            let error = closed_reader(&mut shell(script), deadline)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{script}: {error}");
        }
    }

    #[test]
    fn a_writer_that_outlives_its_deadline_is_killed() {
        let started = Instant::now();
        let error = closed_reader(
            &mut shell("echo line; exec sleep 30"),
            Duration::from_millis(200),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("still running"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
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
        assert_eq!(verify_sums(dist.path()).unwrap(), "1 files");

        fs::write(dist.path().join("b.tar.xz"), "b").unwrap();
        let error = verify_sums(dist.path()).unwrap_err().to_string();
        assert!(error.contains("does not list b.tar.xz"), "{error}");

        fs::remove_file(dist.path().join("b.tar.xz")).unwrap();
        fs::write(dist.path().join("a.tar.gz"), "changed").unwrap();
        let error = verify_sums(dist.path()).unwrap_err().to_string();
        assert!(error.contains("a.tar.gz has sha256"), "{error}");

        fs::write(dist.path().join("SHA256SUMS"), "malformed\n").unwrap();
        assert!(verify_sums(dist.path()).is_err());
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

    #[test]
    fn the_notice_must_name_the_pin_and_each_required_statement() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("THIRD-PARTY/php")).unwrap();
        fs::write(
            root.path().join("THIRD-PARTY/php/SUMMARY.json"),
            r#"{"artifacts": {"libjpeg": {"license": "IJG"}}}"#,
        )
        .unwrap();
        let ijg = "This software is based in part on the work of the Independent JPEG Group.";
        fs::write(
            root.path().join("NOTICE"),
            format!("links PHP 8.5.12\n{ijg}\n"),
        )
        .unwrap();
        assert_eq!(
            check_notice(root.path(), "8.5.12").unwrap(),
            "2 required texts"
        );
        let error = check_notice(root.path(), "8.4.27").unwrap_err().to_string();
        assert!(error.contains("PHP 8.4.27"), "{error}");

        fs::write(root.path().join("NOTICE"), "links PHP 8.5.12\n").unwrap();
        let error = check_notice(root.path(), "8.5.12").unwrap_err().to_string();
        assert!(error.contains("Independent JPEG Group"), "{error}");
    }

    #[test]
    fn a_command_s_stdout_counts_only_on_success() {
        assert_eq!(stdout(&mut shell("printf 7")).unwrap(), "7");
        let error = stdout(&mut shell("echo why >&2; exit 3"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("why"), "{error}");
        assert_eq!(expect("7".to_string(), "7").unwrap(), "7");
        assert!(expect("8".to_string(), "7").is_err());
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
    fn the_glibc_floor_is_the_newest_symbol_version() {
        let symbols = "\
0000 DF *UND* 0000 (GLIBC_2.2.5) memcpy
0000 DF *UND* 0000 (GLIBC_2.17) clock_gettime
0000 DF *UND* 0000 (GLIBC_2.9) pipe2
0000 DF *UND* 0000 (GLIBC_PRIVATE) __libc_x
";
        assert_eq!(glibc_floor(symbols).unwrap(), "2.17");
        assert_eq!(glibc_floor("no versions"), None);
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
    }
}
