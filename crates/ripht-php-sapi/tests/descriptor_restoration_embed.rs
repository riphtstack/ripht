//! Descriptor ownership under the SAPI name used by the serving host.
//!
//! `php_stream_url_wrap_php` gives the embed SAPI duplicates of descriptors
//! 0, 1, and 2 for the request constants. An extension's request-shutdown
//! function may then mark `STDOUT` and `STDERR` with `PHP_STREAM_FLAG_NO_CLOSE`
//! (Swoole does, in `PHP_RSHUTDOWN_FUNCTION(swoole)`). Without a stream-local
//! ownership rule, Zend releases the three resources but preserves those two
//! handles, leaking two descriptors per invocation.
//!
//! This guard lives in one test binary and one test because configuration
//! is process-global (and a Swoole build does not support changing carrier
//! threads).

#![cfg(unix)]

mod support;

use std::collections::BTreeSet;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::TempDir;

use ripht_php_sapi::prelude::*;

const REQUESTS: usize = 200;
const CLI_FAMILY_SAPI_ENV: &str = "RIPHT_TEST_CLI_FAMILY_SAPI";
const STDOUT_WARMUP_MARKER: &[u8] = b"ripht-stdout-warmup\n";
const STDERR_WARMUP_MARKER: &[u8] = b"ripht-stderr-warmup\n";
const STDOUT_LOOP_MARKER: &[u8] = b"ripht-stdout-loop\n";
const STDERR_LOOP_MARKER: &[u8] = b"ripht-stderr-loop\n";

unsafe extern "C" {
    fn ripht_sapi_register_cli_file_handles();
}

fn census() -> BTreeSet<i32> {
    let listed: Vec<i32> = std::fs::read_dir("/dev/fd")
        .expect("the fd directory is listable")
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .parse()
                .ok()
        })
        .collect();

    // The directory handle is gone by here, so the census cannot count itself.
    listed
        .into_iter()
        // SAFETY: F_GETFD reads one flag and fails with EBADF on a closed fd.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } != -1)
        .collect()
}

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// A FILE* cast script, in a directory removed when the returned directory
/// drops. A directory holds no descriptor, so the census stays unchanged.
fn file_cast_script() -> (TempDir, PathBuf) {
    let directory = tempfile::Builder::new()
        .prefix("ripht-stdio-file-cast-")
        .tempdir()
        .unwrap();
    let path = directory
        .path()
        .join("file_cast.php");
    std::fs::write(
        &path,
        r#"<?php
$filter = null;
if (PHP_OS_FAMILY === 'Linux') {
    $filter = stream_filter_append(STDOUT, 'string.toupper');
    if ($filter === false) {
        exit(91);
    }
}

$curl = curl_init();
if ($curl === false || !curl_setopt($curl, CURLOPT_STDERR, STDOUT)) {
    exit(92);
}

echo 'file-cast-ok';
"#,
    )
    .expect("failed to write FILE* cast fixture");

    (directory, path)
}

fn execute_cli(path: impl AsRef<Path>) -> ExecutionResult {
    let request = CliRequest::new()
        .build(path)
        .expect("build failed");

    RiphtSapi::execute(request).expect("execute failed")
}

fn assert_table_unchanged(expected: &BTreeSet<i32>, after: &str) {
    let actual = census();

    assert_eq!(
        &actual, expected,
        "descriptor table moved after {after}: {expected:?} became {actual:?}"
    );
}

fn duplicate_fd(fd: RawFd) -> OwnedFd {
    // SAFETY: `dup` creates an independently owned descriptor on success.
    let duplicate = unsafe { libc::dup(fd) };
    assert!(
        duplicate >= 0,
        "failed to duplicate fd {fd}: {}",
        std::io::Error::last_os_error()
    );

    // SAFETY: `duplicate` is a new descriptor owned by this function.
    unsafe { OwnedFd::from_raw_fd(duplicate) }
}

fn fd_identity(fd: RawFd) -> (libc::dev_t, libc::ino_t) {
    let mut stat = MaybeUninit::<libc::stat>::uninit();

    // SAFETY: `stat` points to writable storage for one `libc::stat`.
    let status = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    assert_eq!(
        status,
        0,
        "failed to inspect fd {fd}: {}",
        std::io::Error::last_os_error()
    );

    // SAFETY: a successful `fstat` initialized the full structure.
    let stat = unsafe { stat.assume_init() };
    (stat.st_dev, stat.st_ino)
}

struct ProcessStandardIdentity {
    stdin: OwnedFd,
    stdout: OwnedFd,
    stderr: OwnedFd,
}

impl ProcessStandardIdentity {
    fn capture() -> Self {
        Self {
            stdin: duplicate_fd(libc::STDIN_FILENO),
            stdout: duplicate_fd(libc::STDOUT_FILENO),
            stderr: duplicate_fd(libc::STDERR_FILENO),
        }
    }

    fn assert_unchanged(&self, after: &str) {
        for (process_fd, saved_fd, name) in [
            (libc::STDIN_FILENO, self.stdin.as_raw_fd(), "stdin"),
            (libc::STDOUT_FILENO, self.stdout.as_raw_fd(), "stdout"),
            (libc::STDERR_FILENO, self.stderr.as_raw_fd(), "stderr"),
        ] {
            assert_eq!(
                fd_identity(process_fd),
                fd_identity(saved_fd),
                "{after} replaced process {name}"
            );
        }
    }
}

fn write_all(fd: RawFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is readable for its full length, and `write` does not
        // retain the pointer after returning.
        let written =
            unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }

            panic!("failed to write marker to fd {fd}: {error}");
        }

        assert_ne!(written, 0, "write to fd {fd} made no progress");
        bytes = &bytes[written as usize..];
    }
}

fn write_output_markers(stdout: &[u8], stderr: &[u8]) {
    write_all(libc::STDOUT_FILENO, stdout);
    write_all(libc::STDERR_FILENO, stderr);
}

fn assert_contains_marker(actual: &[u8], marker: &[u8], stream: &str) {
    assert!(
        actual
            .windows(marker.len())
            .any(|window| window == marker),
        "{stream} did not reach its inherited pipe; output was {:?}",
        String::from_utf8_lossy(actual)
    );
}

#[derive(Clone, Copy)]
enum DeliveryStop {
    Cancel,
    ClientClose,
}

struct StoppingSink {
    stop: DeliveryStop,
    control: Arc<ExecutionControl>,
    finished: bool,
}

impl StoppingSink {
    fn new(stop: DeliveryStop, control: Arc<ExecutionControl>) -> Self {
        Self {
            stop,
            control,
            finished: false,
        }
    }
}

impl ResponseSink for StoppingSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        match self.stop {
            DeliveryStop::Cancel => {
                self.control.cancel();
                SinkResult::Continue
            }
            DeliveryStop::ClientClose => SinkResult::Closed,
        }
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        self.finished
    }
}

struct DuplicateRegistrationHooks {
    attempted: Arc<AtomicBool>,
}

impl DuplicateRegistrationHooks {
    fn new(attempted: Arc<AtomicBool>) -> Self {
        Self { attempted }
    }
}

impl ExecutionHooks for DuplicateRegistrationHooks {
    fn on_request_started(&mut self) {
        if !self
            .attempted
            .swap(true, Ordering::SeqCst)
        {
            // SAFETY: this hook runs synchronously on the engine thread during
            // an active request. Its existing constants force the shim's
            // rejected-registration cleanup path before the script runs.
            unsafe { ripht_sapi_register_cli_file_handles() };
        }
    }
}

fn cli_family_sapi_child_case() {
    let Ok(sapi_name) = std::env::var(CLI_FAMILY_SAPI_ENV) else {
        return;
    };

    assert!(matches!(sapi_name.as_str(), "cli" | "micro"));
    let standard_identity = ProcessStandardIdentity::capture();
    RiphtSapi::configure(SapiConfig::new().sapi_name(sapi_name.clone()))
        .expect("configure must precede the first start() in this process");

    let path = script("descriptor_plain.php");

    // Staged PHP 8.5.10 gives cli and micro the process handles on their first
    // open, then duplicates them. Prove both halves: the direct handles survive
    // the warmup, and later duplicate-backed requests leave the table flat.
    let warmup = execute_cli(&path);
    assert_eq!(warmup.body_string(), "plain");

    standard_identity.assert_unchanged("the direct-handle request");
    write_output_markers(STDOUT_WARMUP_MARKER, STDERR_WARMUP_MARKER);

    let booted = census();
    for round in 1..=REQUESTS {
        let result = execute_cli(&path);
        assert_eq!(result.status_code(), 200, "request {round} failed");
    }
    assert_table_unchanged(
        &booted,
        &format!("{REQUESTS} duplicate-backed {sapi_name} requests"),
    );
    standard_identity.assert_unchanged("the duplicate-backed requests");
    write_output_markers(STDOUT_LOOP_MARKER, STDERR_LOOP_MARKER);
}

#[test]
fn cli_family_sapi_child() {
    if std::env::var(CLI_FAMILY_SAPI_ENV).is_err() {
        return;
    }

    static CASES: &[support::Case] =
        &[("cli_family_sapi_child", cli_family_sapi_child_case)];

    support::run_on_carrier("descriptor-cli-family", CASES, 1, || {});
}

fn assert_cli_family_sapi_ownership(sapi_name: &str) {
    let output = Command::new(
        std::env::current_exe().expect("test executable path is available"),
    )
    .args(["--exact", "cli_family_sapi_child", "--nocapture"])
    .env(CLI_FAMILY_SAPI_ENV, sapi_name)
    .output()
    .expect("failed to start cli-family SAPI child");

    assert!(
        output.status.success(),
        "{sapi_name} child moved descriptors or replaced a standard stream: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains_marker(
        &output.stdout,
        STDOUT_WARMUP_MARKER,
        "warmup stdout",
    );
    assert_contains_marker(
        &output.stderr,
        STDERR_WARMUP_MARKER,
        "warmup stderr",
    );
    assert_contains_marker(&output.stdout, STDOUT_LOOP_MARKER, "loop stdout");
    assert_contains_marker(&output.stderr, STDERR_LOOP_MARKER, "loop stderr");
}

fn serving_sapi_releases_only_invocation_owned_descriptors_case() {
    assert_cli_family_sapi_ownership("cli");
    assert_cli_family_sapi_ownership("micro");

    RiphtSapi::configure(SapiConfig::new().sapi_name("embed"))
        .expect("configure must precede the first start() in this binary");

    // Boot the engine before the baseline census: the descriptors PHP opens at
    // module startup belong to the booted table, not to the requests below.
    RiphtSapi::start().expect("engine failed to start");
    let booted = census();

    for round in 1..=REQUESTS {
        let result = execute_cli(script("descriptor_plain.php"));
        assert_eq!(result.status_code(), 200, "request {round} failed");
    }
    assert_table_unchanged(&booted, "200 ordinary requests");

    let duplicate_registration_attempted = Arc::new(AtomicBool::new(false));
    let request = CliRequest::new()
        .build(script("sink_events.php"))
        .expect("build failed");
    let duplicate_registration = RiphtSapi::execute_with_hooks(
        request,
        DuplicateRegistrationHooks::new(Arc::clone(
            &duplicate_registration_attempted,
        )),
    )
    .expect("duplicate registration execution failed");
    assert_eq!(duplicate_registration.exit_status(), 0);
    assert!(duplicate_registration_attempted.load(Ordering::SeqCst));
    assert_table_unchanged(&booted, "rejected duplicate stdio constants");

    let closed = execute_cli(script("descriptor_closes_std.php"));
    assert_eq!(closed.body_string(), "closed");
    assert_table_unchanged(&booted, "a script closed its standard streams");

    for (fd, name) in [(0, "stdin"), (1, "stdout"), (2, "stderr")] {
        // SAFETY: querying flags on the process-owned standard descriptor.
        let alive = unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1;
        assert!(alive, "the request closed process {name}");
    }

    let own_file = execute_cli(script("descriptor_own_file.php"));
    assert_eq!(own_file.body_string(), "own-file-ok");
    assert_table_unchanged(&booted, "a request left its own file open");

    // cURL requests a FILE* from STDOUT. Linux adds a filter first so PHP must
    // use its FOPENCOOKIE cast path; Darwin exercises the direct stdio cast.
    // Both paths depend on the original php_stream_ops pointer and on Zend's
    // ordinary cast cleanup running after the no-close flag is cleared.
    let (cast_directory, cast_script) = file_cast_script();
    let file_cast = execute_cli(&cast_script);
    cast_directory
        .close()
        .expect("failed to remove FILE* cast fixture");
    assert_eq!(file_cast.exit_status(), 0);
    assert_eq!(
        file_cast
            .body_string()
            .to_ascii_lowercase(),
        "file-cast-ok"
    );
    assert_table_unchanged(&booted, "a FILE* cast of request stdout");

    let exited = execute_cli(script("descriptor_exit.php"));
    assert_eq!(exited.exit_status(), 3);
    assert_table_unchanged(&booted, "a request called exit(3)");

    let request = CliRequest::new()
        .with_ini("memory_limit", "8M")
        .build(script("descriptor_fatal.php"))
        .expect("build failed");
    let fatal = RiphtSapi::execute(request).expect("fatal execution failed");
    assert_eq!(fatal.status_code(), 200);
    assert_ne!(fatal.exit_status(), 0);
    assert_table_unchanged(&booted, "a contained fatal bailout");

    let control = Arc::new(ExecutionControl::default());
    let request = WebRequest::get()
        .build(script("sink_events.php"))
        .expect("build failed");
    let cancelled = RiphtSapi::execute_with_sink_and_options(
        request,
        StoppingSink::new(DeliveryStop::Cancel, Arc::clone(&control)),
        ExecutionOptions::with_control(control),
    )
    .expect("cancelled execution failed");
    assert!(cancelled.aborted);
    assert_eq!(cancelled.abort_reason, Some(AbortReason::HostAbort));
    assert_table_unchanged(&booted, "host cancellation");

    let control = Arc::new(ExecutionControl::default());
    let request = WebRequest::get()
        .build(script("sink_events.php"))
        .expect("build failed");
    let self_closed = RiphtSapi::execute_with_sink_and_options(
        request,
        StoppingSink::new(DeliveryStop::ClientClose, Arc::clone(&control)),
        ExecutionOptions::with_control(control),
    )
    .expect("client-closed execution failed");
    assert!(self_closed.client_closed);
    assert!(!self_closed.aborted);
    assert_table_unchanged(&booted, "the sink reported a closed client");

    let recovered = execute_cli(script("descriptor_plain.php"));
    assert_eq!(recovered.body_string(), "plain");
    assert_table_unchanged(&booted, "the recovery request");
}

#[test]
fn serving_sapi_releases_only_invocation_owned_descriptors() {
    static CASES: &[support::Case] = &[(
        "serving_sapi_releases_only_invocation_owned_descriptors",
        serving_sapi_releases_only_invocation_owned_descriptors_case,
    )];

    support::run_on_carrier("descriptor-embed", CASES, 1, || {});
}
