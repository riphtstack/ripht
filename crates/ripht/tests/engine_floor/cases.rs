//! The engine floor cases, and the driver that runs each in a fresh process.
//!
//! This binary runs without the libtest harness. With no case selected it is the
//! driver: it runs every case in a fresh subprocess of itself, because the engine
//! starts once per process, and exits nonzero when any case fails. A case process
//! calls `EngineProcess::enter` first — except the one case that proves what an
//! unwired process does — so a fork child it spawns (this same binary) boots from
//! inside `enter` and never reaches the case code.

use std::env;
use std::error::Error;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native;
use ripht::advanced::extension::{
    DuplexHandler, DuplexSocket, EngineProcess, FingerprintSecret, ForkBoot, RuntimeFloorExtension,
    native_functions,
};
use ripht::execution::CliRequest;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use serde_json::Value;

/// Selects the case a subprocess runs.
const CASE_ENV: &str = "RIPHT_TEST_FLOOR_CASE";

/// Names the file the duplex handler writes when its peer closes.
const MARKER_ENV: &str = "RIPHT_TEST_FLOOR_MARKER";

/// The duplex endpoint whose handler writes the marker file on EOF.
const EOF_ENDPOINT: &str = "eof-marker";

/// How long one case subprocess may run.
const CASE_BOUND: Duration = Duration::from_secs(60);

/// How long `shutdown` waits for duplex handlers.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A key file secret longer than HMAC's block size, so the fork transfers it as
/// its digest.
#[cfg(unix)]
const LONG_KEY: &[u8] =
    b"engine-floor-known-key-bytes-longer-than-the-sha256-block-size-0123456789";

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

type CaseResult = Result<(), Box<dyn Error>>;

/// A named case and the body a case subprocess runs.
type Case = (&'static str, fn(EngineProcess) -> CaseResult);

/// A finished subprocess: its exit code, stdout, and stderr.
type Finished = (Option<i32>, Vec<u8>, Vec<u8>);

const CASES: &[Case] = &[
    (
        "process_run_refuses_without_a_fork_boot",
        process_run_refuses_without_a_fork_boot,
    ),
    (
        "preamble_is_consumed_before_php_reads",
        preamble_is_consumed_before_php_reads,
    ),
    (
        "preamble_rejects_bad_version_before_engine_start",
        preamble_rejects_bad_version_before_engine_start,
    ),
    #[cfg(unix)]
    ("child_stdin_is_dev_null", child_stdin_is_dev_null),
    (
        "child_environ_has_no_fork_markers",
        child_environ_has_no_fork_markers,
    ),
    #[cfg(unix)]
    (
        "child_environ_has_no_fork_markers_and_no_secret",
        child_environ_has_no_fork_markers_and_no_secret,
    ),
    (
        "the_secret_crosses_out_of_band",
        the_secret_crosses_out_of_band,
    ),
    (
        "shutdown_closes_duplex_handles_before_exit",
        shutdown_closes_duplex_handles_before_exit,
    ),
    #[cfg(unix)]
    ("start_ignores_sigpipe", start_ignores_sigpipe),
];

/// The one case that must run without `EngineProcess::enter`.
const UNWIRED_CASE: &str = "process_run_refuses_when_the_entry_is_not_wired";

/// Writes the marker file once its peer closes the channel.
fn mark_on_eof(endpoint: DuplexSocket) {
    let mut sink = Vec::new();

    if let Ok(mut stream) = endpoint.into_std() {
        let _ = stream.read_to_end(&mut sink);
    }

    if let Some(path) = env::var_os(MARKER_ENV) {
        let _ = fs::write(path, b"eof");
    }
}

const MARK_ON_EOF: DuplexHandler = mark_on_eof;

/// Declares `Duplex` and serves [`EOF_ENDPOINT`].
struct EofMarker;

impl EngineExtension for EofMarker {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("floor-test-eof").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.duplex()?.endpoint(EOF_ENDPOINT, MARK_ON_EOF)
    }
}

fn extensions() -> RegisteredExtensions {
    ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .extension(EofMarker)
        .build()
        .expect("the test extension set builds")
}

pub(super) fn main() -> ExitCode {
    let case = env::var(CASE_ENV).ok();

    if case.as_deref() == Some(UNWIRED_CASE) {
        return report(process_run_refuses_when_the_entry_is_not_wired());
    }

    let process = match EngineProcess::enter(extensions()) {
        Ok(process) => process,
        Err(error) => {
            eprintln!("enter failed: {error}");

            return ExitCode::FAILURE;
        }
    };

    let Some(case) = case else {
        drop(process);

        return drive();
    };

    let Some((_, run)) = CASES.iter().find(|(name, _)| *name == case) else {
        eprintln!("unknown case {case}");

        return ExitCode::FAILURE;
    };

    report(run(process))
}

fn report(result: CaseResult) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("case failed: {error}");

            ExitCode::FAILURE
        }
    }
}

/// Runs every case in its own subprocess and reports each by name.
fn drive() -> ExitCode {
    let names = std::iter::once(UNWIRED_CASE).chain(CASES.iter().map(|(name, _)| *name));
    let mut failed = 0;

    for name in names {
        match run_case_process(name) {
            Ok(()) => println!("test {name} ... ok"),
            Err(error) => {
                failed += 1;
                println!("test {name} ... FAILED\n{error}");
            }
        }
    }

    if failed == 0 {
        println!("engine_floor: all cases passed");

        return ExitCode::SUCCESS;
    }

    println!("engine_floor: {failed} case(s) failed");

    ExitCode::FAILURE
}

fn run_case_process(name: &str) -> Result<(), String> {
    let exe = env::current_exe().map_err(|error| error.to_string())?;
    // A piped stdin, held open until the case ends, so a fork child that inherited
    // it instead of `/dev/null` is caught.
    let child = Command::new(exe)
        .env(CASE_ENV, name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let (status, stdout, stderr) = wait_bounded(child, CASE_BOUND)?;

    if status == Some(0) {
        return Ok(());
    }

    Err(format!(
        "  exit {status:?}\n  stdout: {}\n  stderr: {}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    ))
}

/// Waits for `child` up to `bound`, killing it past the bound, and returns its
/// exit code with everything it wrote.
fn wait_bounded(mut child: Child, bound: Duration) -> Result<Finished, String> {
    let deadline = Instant::now() + bound;

    loop {
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            break;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();

            return Err(format!("timed out after {bound:?}"));
        }

        std::thread::sleep(Duration::from_millis(10));
    }

    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;

    Ok((output.status.code(), output.stdout, output.stderr))
}

fn fixture_autoload() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fork_boot/autoload.php")
}

fn cli_config() -> SapiConfig {
    SapiConfig::new()
        .sapi_name("cli")
        .ini_entry("max_execution_time", "0")
}

/// Runs inline PHP and returns its output parsed as JSON.
fn run_json(code: &str) -> Result<Value, Box<dyn Error>> {
    let result = Engine::execute_cli(CliRequest::new().build_inline(code))?;
    let body = result.body_string();

    serde_json::from_str(&body).map_err(|error| format!("{error}: {body}").into())
}

/// The parent side of one fork: run, send one init frame, read one reply, reap.
/// `needle` is sent in the init frame for the child's environment scan.
fn fork_round_trip(needle: &str) -> Result<Value, Box<dyn Error>> {
    let code = r#"
        function floor_read_exact(int $h, int $n): ?string {
            $buffer = '';
            while (strlen($buffer) < $n) {
                $read = ripht_fd_read($h, $n - strlen($buffer));
                if (($read['ok'] ?? false) !== true || $read['data'] === '') {
                    return null;
                }
                $buffer .= $read['data'];
            }
            return $buffer;
        }
        $run = ripht_process_run();
        if (($run['ok'] ?? false) !== true) {
            echo json_encode(['run' => $run]);
            return;
        }
        $body = 'engine-floor-wire-body';
        $mint = ripht_fingerprint_mint($body);
        $init = json_encode(['body' => $body, 'fp' => $mint['fp'] ?? '', 'needle' => hex2bin('NEEDLE_HEX')]);
        $frame = pack('N', strlen($init)) . $init;
        while ($frame !== '') {
            $written = ripht_fd_write($run['handle'], $frame);
            if (($written['ok'] ?? false) !== true) {
                echo json_encode(['run' => ['ok' => true], 'write' => $written]);
                return;
            }
            $frame = substr($frame, $written['written']);
        }
        $prefix = floor_read_exact($run['handle'], 4);
        $reply = $prefix === null ? null : floor_read_exact($run['handle'], unpack('N', $prefix)[1]);
        $reaped = ripht_process_reap($run['pid']);
        echo json_encode([
            'run' => ['ok' => true],
            'init' => base64_encode($init),
            'parent_mint' => $mint,
            'reply' => $reply === null ? null : json_decode($reply, true),
            'child_exit' => $reaped['exit'] ?? $reaped,
            'root_secret_env_absent' => getenv('RIPHT_FP_SECRET') === false,
        ]);
    "#
    .replace("NEEDLE_HEX", &hex(needle.as_bytes()));

    run_json(&code)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Starts a forking engine: fork boot, `secret`, and a `cli` engine.
fn start_forking(process: &EngineProcess, secret: FingerprintSecret) -> CaseResult {
    process.fork_boot(ForkBoot::autoload(fixture_autoload()))?;
    process.fingerprint_secret(secret)?;
    process.start(cli_config())?;

    Ok(())
}

/// A reply the child sent, after checking the round trip completed.
fn child_reply(round_trip: &Value) -> Result<&Value, Box<dyn Error>> {
    if round_trip["child_exit"] != 0 {
        return Err(format!("child exited {}: {round_trip}", round_trip["child_exit"]).into());
    }

    let reply = &round_trip["reply"];

    if !reply.is_object() {
        return Err(format!("no reply frame: {round_trip}").into());
    }

    Ok(reply)
}

fn ensure(condition: bool, message: impl FnOnce() -> String) -> CaseResult {
    if condition {
        return Ok(());
    }

    Err(message().into())
}

// ---------------------------------------------------------------------------
// Cases
// ---------------------------------------------------------------------------

/// A process that starts the engine with the floor's natives but never entered
/// `EngineProcess` must refuse to fork.
fn process_run_refuses_when_the_entry_is_not_wired() -> CaseResult {
    let set = extensions();

    native::configure(cli_config(), native_functions(&set))?;
    Engine::start()?;

    let value = run_json("echo json_encode(ripht_process_run());")?;

    ensure(value["reason"] == "fork_entry_unwired", || {
        format!("expected fork_entry_unwired, got {value}")
    })
}

fn process_run_refuses_without_a_fork_boot(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let value = run_json("echo json_encode(ripht_process_run());")?;

    ensure(value["reason"] == "fork_boot_unavailable", || {
        format!("expected fork_boot_unavailable, got {value}")
    })
}

/// The child's first frame is byte-for-byte the parent's init frame: the preamble
/// ahead of it on the same stream was consumed by the child's Rust, exactly.
fn preamble_is_consumed_before_php_reads(process: EngineProcess) -> CaseResult {
    start_forking(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = fork_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["init"] == round_trip["init"], || {
        format!(
            "child read {} but parent sent {}",
            reply["init"], round_trip["init"]
        )
    })
}

/// A child handed a preamble of an unknown version exits 98 before its engine
/// starts and writes nothing to stdout; so does one whose channel closes empty.
fn preamble_rejects_bad_version_before_engine_start(_process: EngineProcess) -> CaseResult {
    let autoload = fixture_autoload();
    let autoload = autoload.as_os_str().as_encoded_bytes();
    let mut body = Vec::new();

    body.extend_from_slice(b"RPF");
    body.push(2);
    body.extend_from_slice(&u32::try_from(autoload.len())?.to_be_bytes());
    body.extend_from_slice(autoload);
    body.extend_from_slice(&0_u32.to_be_bytes());

    let mut frame = u32::try_from(body.len())?.to_be_bytes().to_vec();

    frame.extend_from_slice(&body);

    for (label, preamble) in [("bad version", frame), ("empty channel", Vec::new())] {
        let (status, stdout, stderr) = spawn_crafted_child(&preamble)?;

        ensure(status == Some(98), || {
            format!(
                "{label}: expected exit 98, got {status:?}; stderr {}",
                String::from_utf8_lossy(&stderr)
            )
        })?;
        ensure(stdout.is_empty(), || {
            format!("{label}: stdout was {:?}", String::from_utf8_lossy(&stdout))
        })?;
        ensure(
            String::from_utf8_lossy(&stderr).contains("preamble"),
            || {
                format!(
                    "{label}: stderr names no preamble: {}",
                    String::from_utf8_lossy(&stderr)
                )
            },
        )?;
    }

    Ok(())
}

/// Spawns this binary as a fork child over a socketpair carrying `preamble`, then
/// closes the parent end so the child sees EOF after it.
#[cfg(unix)]
fn spawn_crafted_child(preamble: &[u8]) -> Result<Finished, Box<dyn Error>> {
    use std::io::Write;

    let (mut parent, child_end) = UnixStream::pair()?;

    clear_cloexec(&child_end)?;
    parent.write_all(preamble)?;

    let child = Command::new(env::current_exe()?)
        .env("RIPHT_FORK_CHILD", "1")
        .env("RIPHT_FORK_CHILD_FD", child_end.as_raw_fd().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    drop(child_end);
    drop(parent);

    Ok(wait_bounded(child, CASE_BOUND)?)
}

/// Spawns this binary as a fork child over a loopback pair carrying `preamble`,
/// then closes the parent end so the child sees EOF after it. The child end is
/// made inheritable for `Command`, which inherits every inheritable handle.
#[cfg(windows)]
fn spawn_crafted_child(preamble: &[u8]) -> Result<Finished, Box<dyn Error>> {
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut parent = TcpStream::connect(listener.local_addr()?)?;
    let (child_end, _) = listener.accept()?;
    let raw = child_end.as_raw_socket();

    // SAFETY: `raw` is the open socket `child_end` owns for the call;
    // `SetHandleInformation` only sets its inherit flag.
    if unsafe {
        SetHandleInformation(
            raw as usize as HANDLE,
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }

    parent.write_all(preamble)?;

    let child = Command::new(env::current_exe()?)
        .env("RIPHT_FORK_CHILD", "1")
        .env("RIPHT_FORK_CHILD_FD", raw.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    drop(child_end);
    drop(parent);

    Ok(wait_bounded(child, CASE_BOUND)?)
}

#[cfg(unix)]
fn clear_cloexec(stream: &UnixStream) -> CaseResult {
    // SAFETY: F_GETFD/F_SETFD only read and rewrite the descriptor flags of an fd
    // this test owns.
    let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) };

    // SAFETY: as above.
    if flags < 0
        || unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(())
}

#[cfg(unix)]
fn child_stdin_is_dev_null(process: EngineProcess) -> CaseResult {
    start_forking(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = fork_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["stdin_is_dev_null"] == true, || {
        format!("child stdin is not /dev/null: {reply}")
    })
}

/// Neither fork marker survives into the child's environment, and the root sees
/// no secret variable.
fn child_environ_has_no_fork_markers(process: EngineProcess) -> CaseResult {
    start_forking(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = fork_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    for field in ["marker_absent", "fd_absent", "secret_env_absent"] {
        ensure(reply[field] == true, || {
            format!("{field} is false: {reply}")
        })?;
    }

    ensure(round_trip["root_secret_env_absent"] == true, || {
        format!("the root sees a secret variable: {round_trip}")
    })
}

/// Neither fork marker survives into the child's environment, and the key — a
/// known key-file secret here — appears in no name or value of it, nor in the
/// root's.
#[cfg(unix)]
fn child_environ_has_no_fork_markers_and_no_secret(process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let key_path = directory.path().join("fingerprint.key");

    fs::write(&key_path, LONG_KEY)?;
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;

    let secret = FingerprintSecret::from_key_file(&key_path)?.ok_or("key file missing")?;

    start_forking(&process, secret)?;

    let needle = std::str::from_utf8(LONG_KEY)?;
    let round_trip = fork_round_trip(needle)?;
    let reply = child_reply(&round_trip)?;

    for field in ["marker_absent", "fd_absent", "secret_env_absent"] {
        ensure(reply[field] == true, || {
            format!("{field} is false: {reply}")
        })?;
    }

    ensure(reply["needle_in_environ"] == false, || {
        format!("the key is in the child environment: {reply}")
    })?;
    ensure(round_trip["root_secret_env_absent"] == true, || {
        format!("the root sees a secret variable: {round_trip}")
    })?;
    ensure(
        env::vars_os().all(|(name, value)| {
            !name
                .as_encoded_bytes()
                .windows(LONG_KEY.len())
                .any(|window| window == LONG_KEY)
                && !value
                    .as_encoded_bytes()
                    .windows(LONG_KEY.len())
                    .any(|window| window == LONG_KEY)
        }),
        || "the key is in the root process environment".to_string(),
    )?;
    ensure(reply["verify"]["ok"] == true, || {
        format!("a long key's wire does not verify in the child: {reply}")
    })
}

/// A wire minted in the parent under an ephemeral secret verifies in the child,
/// and the child mints the identical fingerprint.
fn the_secret_crosses_out_of_band(process: EngineProcess) -> CaseResult {
    start_forking(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = fork_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["verify"]["ok"] == true, || {
        format!("the parent's wire does not verify in the child: {reply}")
    })?;
    ensure(
        reply["mint"]["fp"] == round_trip["parent_mint"]["fp"],
        || format!("child and parent mint differently: {round_trip}"),
    )
}

/// A duplex channel PHP never closed is closed by `shutdown`, so its handler sees
/// EOF and finishes inside the grace.
fn shutdown_closes_duplex_handles_before_exit(process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let marker = directory.path().join("eof.marker");

    // SAFETY: this case process is single-threaded here: no duplex handler has been
    // spawned yet, and nothing else reads the environment concurrently.
    unsafe {
        env::set_var(MARKER_ENV, &marker);
    }

    process.start(cli_config())?;

    let opened = run_json(&format!(
        "echo json_encode(ripht_duplex_open('{EOF_ENDPOINT}'));"
    ))?;

    ensure(opened["ok"] == true, || format!("open refused: {opened}"))?;
    ensure(!marker.exists(), || {
        "the handler saw EOF before shutdown".to_string()
    })?;

    process.shutdown(SHUTDOWN_GRACE);

    ensure(marker.exists(), || {
        "shutdown returned with the duplex handle still open".to_string()
    })
}

/// `start` leaves `SIGPIPE` ignored even when the process began with the default
/// disposition.
#[cfg(unix)]
fn start_ignores_sigpipe(process: EngineProcess) -> CaseResult {
    // SAFETY: `signal` only sets this process's SIGPIPE disposition. The Rust
    // runtime ignores SIGPIPE before `main`; the default is restored so the case
    // proves `start` itself ignores it.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    process.start(cli_config())?;

    let disposition = sigpipe_disposition()?;

    ensure(disposition == libc::SIG_IGN, || {
        format!("SIGPIPE disposition is {disposition:#x}, not SIG_IGN")
    })
}

#[cfg(unix)]
fn sigpipe_disposition() -> Result<libc::sighandler_t, Box<dyn Error>> {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: a null new action only queries; `current` is a valid out pointer.
    if unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut current) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(current.sa_sigaction)
}
