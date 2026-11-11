//! The runtime floor inside a real `serve` worker.
//!
//! This binary is its own PHP worker and its own fork child: the runtime bundle
//! copies the test executable, a worker start re-enters `main`, and a
//! `ripht_process_run` inside a worker re-executes the worker. It runs without the
//! libtest harness, so the process exit code is the result.
//!
//! ```text
//! main
//! -> EngineProcess::enter(set)      a fork child boots here and never returns
//! -> is_worker_process()            worker: fork boot, SIGPIPE default, serve
//! -> otherwise                      driver: one server, every case in order
//! ```
//!
//! `enter` runs before the worker check because a fork child inherits the
//! worker's environment, including the token that marks a worker.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::env;
use std::error::Error;
use std::ffi::c_void;
use std::fs;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::advanced::execution::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht::advanced::extension::{EngineProcess, ForkBoot, RuntimeFloorExtension};
use ripht::app::RuntimeIdentity;
use ripht::environment::EnvironmentSource;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, PoolConfig, RunningServer, RuntimeBundle, WorkerCount};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use support::serve_fixture::{PHP_VERSION, request, response_body, stop, write_runtime_bundle};

/// The worker environment key naming the autoload file a fork child requires.
const FORK_BOOT_ENV: &str = "RIPHT_TEST_FLOOR_FORK_BOOT";

/// The line the fixture's fork child writes to its stdout.
const CHILD_ECHO: &str = "floor-serve-child-echo";

/// How long a pool waits for one worker to announce itself.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(50);

/// How long `start` may take before the test calls it hung.
const START_BOUND: Duration = Duration::from_secs(60);

/// How long one HTTP exchange may take, a fork round trip included.
const REQUEST_BOUND: Duration = Duration::from_secs(20);

/// How long a read of `STDIN` may take in a worker, where it must meet end of
/// file at once rather than wait on the host's request pipe.
const STDIN_EOF_BOUND: Duration = Duration::from_millis(200);

/// The size of the request body the `php://input` case posts.
const INPUT_BODY_LENGTH: usize = 24 * 1024;

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

type CaseResult = Result<(), Box<dyn Error>>;

unsafe extern "C" fn zif_sigpipe_ignored(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains Rust panics.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_call| {
            Ok(sigpipe_ignored().map_or(PhpValue::Null, PhpValue::from))
        })
    };
}

unsafe extern "C" fn zif_signal_dispositions(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains Rust panics.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_call| {
            Ok(PhpValue::assoc([
                ("sigint", PhpValue::from(disposition(libc::SIGINT))),
                ("sigterm", PhpValue::from(disposition(libc::SIGTERM))),
            ]))
        })
    };
}

static SIGPIPE_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type_nullable(NativeType::Bool, true, 0)];

static DISPOSITIONS_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

static SIGPIPE_FUNCTIONS: [Function; 2] = [
    // SAFETY: the name and arginfo point to immutable static data, and the
    // handler uses PHP's native function calling convention.
    unsafe {
        Function::new_unchecked(
            c"ripht_test_sigpipe_ignored".as_ptr(),
            zif_sigpipe_ignored,
            SIGPIPE_ARGINFO.as_ptr().cast(),
            0,
        )
    },
    // SAFETY: as above.
    unsafe {
        Function::new_unchecked(
            c"ripht_test_signal_dispositions".as_ptr(),
            zif_signal_dispositions,
            DISPOSITIONS_ARGINFO.as_ptr().cast(),
            0,
        )
    },
];

/// `signo`'s disposition in this process, read without changing it: `default`,
/// `ignore`, `handler`, or `unreadable`.
fn disposition(signo: libc::c_int) -> &'static str {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: a null new action only queries; `current` is a valid out pointer.
    if unsafe { libc::sigaction(signo, std::ptr::null(), &raw mut current) } != 0 {
        return "unreadable";
    }

    match current.sa_sigaction {
        libc::SIG_DFL => "default",
        libc::SIG_IGN => "ignore",
        _ => "handler",
    }
}

/// Whether this process ignores `SIGPIPE`, read without changing it, or `None`
/// when the disposition cannot be read.
fn sigpipe_ignored() -> Option<bool> {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: a null new action only queries; `current` is a valid out pointer.
    if unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &raw mut current) } != 0 {
        return None;
    }

    Some(current.sa_sigaction == libc::SIG_IGN)
}

/// Lets a request report the worker's `SIGPIPE`, `SIGINT`, and `SIGTERM`
/// dispositions.
struct SigpipeProbe;

impl EngineExtension for SigpipeProbe {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("floor-serve-sigpipe").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.php()?.functions(&SIGPIPE_FUNCTIONS)
    }
}

/// The set the worker enters with and the host expects: the host compares the
/// worker's fingerprint of it byte for byte.
fn extensions() -> RegisteredExtensions {
    ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .extension(SigpipeProbe)
        .build()
        .expect("the test extension set builds")
}

fn main() -> ExitCode {
    let process = match EngineProcess::enter(extensions()) {
        Ok(process) => process,
        Err(error) => {
            eprintln!("enter failed: {error}");

            return ExitCode::FAILURE;
        }
    };

    if ripht::is_worker_process() {
        return match run_worker(&process) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("engine_floor_serve worker failed: {error}");

                ExitCode::FAILURE
            }
        };
    }

    drop(process);

    let driven = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Box::<dyn Error>::from)
        .and_then(|runtime| runtime.block_on(drive()));

    match driven {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("engine_floor_serve: {error}");

            ExitCode::FAILURE
        }
    }
}

/// Serves requests with the floor's fork boot, after restoring the default
/// `SIGPIPE` disposition the Rust runtime replaced before `main`, so the
/// `SIGPIPE` case proves the worker's own startup ignores it.
fn run_worker(process: &EngineProcess) -> Result<(), Box<dyn Error>> {
    if let Some(autoload) = env::var_os(FORK_BOOT_ENV) {
        process.fork_boot(ForkBoot::autoload(autoload))?;
    }

    // SAFETY: `signal` only sets this process's SIGPIPE disposition; no thread
    // exists yet and SIG_DFL installs no handler that could run Rust code.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    Ok(ripht::run_application_worker_in(process)?)
}

/// Starts one server and runs every case against its single worker, reporting
/// each by name. Returns whether every case passed.
async fn drive() -> Result<bool, Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let server = within(START_BOUND, "start the floor serve", fixture.start()).await??;
    let address = server.local_address();
    let control = server.control();
    let mut failed = 0;

    for (name, outcome) in [
        (
            "worker_process_run_child_dispatches_before_the_worker_branch",
            worker_process_run_child_dispatches_before_the_worker_branch(address).await,
        ),
        (
            "forked_child_echo_leaves_the_transport_intact",
            forked_child_echo_leaves_the_transport_intact(address).await,
        ),
        (
            "a_fatal_request_cannot_leak_a_handle_id_to_the_next",
            a_fatal_request_cannot_leak_a_handle_id_to_the_next(address).await,
        ),
        (
            "each_worker_request_has_a_capability_scope",
            each_worker_request_has_a_capability_scope(address).await,
        ),
        (
            "sigpipe_ignored_in_the_worker",
            sigpipe_ignored_in_the_worker(address).await,
        ),
        (
            "interrupt_and_terminate_stay_default_in_the_worker",
            interrupt_and_terminate_stay_default_in_the_worker(address).await,
        ),
        (
            "request_body_arrives_intact_through_php_input",
            request_body_arrives_intact_through_php_input(address).await,
        ),
        (
            "stdin_in_a_serve_worker_reads_eof_immediately",
            stdin_in_a_serve_worker_reads_eof_immediately(address).await,
        ),
        (
            "extension_dir_is_the_runtime_bundles",
            extension_dir_is_the_runtime_bundles(address, &fixture.runtime_root).await,
        ),
    ] {
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(error) => {
                failed += 1;
                println!("test {name} ... FAILED\n{error}");
            }
        }
    }

    stop(server, control).await?;

    if failed == 0 {
        println!("engine_floor_serve: all cases passed");

        return Ok(true);
    }

    println!("engine_floor_serve: {failed} case(s) failed");

    Ok(false)
}

// ---------------------------------------------------------------------------
// Cases
// ---------------------------------------------------------------------------

/// A request's `ripht_process_run` spawns this executable, which inherits the
/// worker token; `enter` boots it as a fork child before `main` reaches the
/// worker branch, so it answers the init frame instead of waiting for a host.
async fn worker_process_run_child_dispatches_before_the_worker_branch(
    address: SocketAddr,
) -> CaseResult {
    let round_trip = get_json(address, "/?case=fork").await?;

    ensure(round_trip["run"]["ok"] == true, || {
        format!("ripht_process_run refused: {round_trip}")
    })?;
    ensure(round_trip["child_exit"] == 0, || {
        format!("the child did not exit 0: {round_trip}")
    })?;
    ensure(round_trip["reply"]["init"] == round_trip["init"], || {
        format!("the child did not answer the init frame: {round_trip}")
    })
}

/// The child's stdout is the worker's application stdout. The worker's response
/// transport is close-on-exec, so the child inherits no pipe above fd 2, its echo
/// never enters the frame stream, and the next request is served normally.
async fn forked_child_echo_leaves_the_transport_intact(address: SocketAddr) -> CaseResult {
    let (status, body) = get(address, "/?case=fork").await?;
    let text = String::from_utf8_lossy(&body);

    ensure(status == 200, || {
        format!("fork request answered {status}: {text}")
    })?;
    ensure(!text.contains(CHILD_ECHO), || {
        format!("the child's echo reached the response body: {text}")
    })?;

    let round_trip: Value = serde_json::from_slice(&body)?;

    ensure(round_trip["child_exit"] == 0, || {
        format!("the child did not exit 0: {round_trip}")
    })?;
    ensure(
        round_trip["reply"]["inherited_pipes"] == serde_json::json!([]),
        || format!("the child inherited a pipe above fd 2: {round_trip}"),
    )?;

    let (status, body) = get(address, "/?case=ping").await?;

    ensure(status == 200 && body == b"pong", || {
        format!(
            "the request after the echo answered {status}: {}",
            String::from_utf8_lossy(&body)
        )
    })
}

/// A request that opens a handle and dies of a PHP fatal leaves nothing the next
/// request can name: the worker resets the floor before it reports the request
/// done, so the id is refused `unknown_handle`.
async fn a_fatal_request_cannot_leak_a_handle_id_to_the_next(address: SocketAddr) -> CaseResult {
    let (_, body) = get(address, "/?case=open_then_fatal").await?;
    let text = String::from_utf8_lossy(&body);

    // The status is 200: `flush()` sent the head before the fatal.
    ensure(text.contains("Call to undefined function"), || {
        format!("the request did not end in a PHP fatal: {text}")
    })?;

    let handle = text
        .split_once("handle=")
        .and_then(|(_, rest)| rest.split_once(';'))
        .and_then(|(digits, _)| digits.parse::<u64>().ok())
        .ok_or_else(|| format!("the fatal request printed no handle: {text}"))?;

    let write = get_json(address, &format!("/?case=write&handle={handle}")).await?;

    ensure(
        write["kind"] == "refused" && write["reason"] == "unknown_handle",
        || format!("handle {handle} from the fatal request was still usable: {write}"),
    )
}

/// Each request opens a fresh capability scope before PHP enters. A malformed
/// handle reaches validation instead of being refused for having no scope, and
/// the same worker can open the next scope after the first request completes.
async fn each_worker_request_has_a_capability_scope(address: SocketAddr) -> CaseResult {
    for request_number in 1..=2 {
        let reported = get_json(address, "/?case=reactor_scope").await?;

        ensure(reported["reason"] == "invalid_handle", || {
            format!("request {request_number} had no usable capability scope: {reported}")
        })?;
    }

    Ok(())
}

/// The worker started the engine through `EngineProcess::start`, which ignores
/// `SIGPIPE` even though the worker restored the default before startup.
async fn sigpipe_ignored_in_the_worker(address: SocketAddr) -> CaseResult {
    let reported = get_json(address, "/?case=sigpipe").await?;

    ensure(reported["sigpipe_ignored"] == true, || {
        format!("SIGPIPE is not ignored in the worker: {reported}")
    })
}

/// A worker never observes signals: SIGINT and SIGTERM keep their default
/// action, so the host's stop reaches it unchanged.
async fn interrupt_and_terminate_stay_default_in_the_worker(address: SocketAddr) -> CaseResult {
    let reported = get_json(address, "/?case=signals").await?;

    ensure(
        reported["sigint"] == "default" && reported["sigterm"] == "default",
        || format!("the worker's SIGINT/SIGTERM are not default: {reported}"),
    )
}

/// Shared extensions load from the runtime bundle's `lib/php/extensions`, not
/// the directory the PHP build compiled in.
async fn extension_dir_is_the_runtime_bundles(
    address: SocketAddr,
    runtime_root: &Path,
) -> CaseResult {
    let (status, body) = get(address, "/?case=extension_dir").await?;
    let expected = fs::canonicalize(runtime_root)?.join("lib/php/extensions");

    ensure(
        status == 200 && body == expected.as_os_str().as_encoded_bytes(),
        || {
            format!(
                "extension_dir is {:?}, not {}",
                String::from_utf8_lossy(&body),
                expected.display()
            )
        },
    )
}

/// The request body reaches PHP as `php://input` byte for byte. The body opens
/// with what reads as a worker frame, a big-endian length and a JSON payload,
/// and repeats one midway, so a body that were parsed as frames, or cut at a
/// frame boundary, would change its length or its digest.
async fn request_body_arrives_intact_through_php_input(address: SocketAddr) -> CaseResult {
    let body = frame_shaped_body();
    let expected_sha256 = hex_sha256(&body);
    let (status, reply) = post(address, "/?case=input", &body).await?;
    let text = String::from_utf8_lossy(&reply);

    ensure(status == 200, || {
        format!("the input request answered {status}: {text}")
    })?;

    let reported: Value = serde_json::from_slice(&reply)
        .map_err(|error| format!("the input reply is not JSON: {error}: {text}"))?;

    ensure(reported["length"] == body.len(), || {
        format!(
            "php://input held a different length than the {} bytes sent: {reported}",
            body.len()
        )
    })?;
    ensure(reported["sha256"] == expected_sha256.as_str(), || {
        format!("php://input held different bytes than were sent ({expected_sha256}): {reported}")
    })
}

/// A request's `STDIN` in a serve worker is `/dev/null`: a read returns no bytes
/// at once and reaches end of file, and the next request is still served, so the
/// read consumed no request frame.
async fn stdin_in_a_serve_worker_reads_eof_immediately(address: SocketAddr) -> CaseResult {
    let reported = get_json(address, "/?case=stdin").await?;

    ensure(reported["read_hex"] == "", || {
        format!("reading STDIN returned bytes: {reported}")
    })?;
    ensure(reported["eof"] == true, || {
        format!("STDIN was not at end of file after the read: {reported}")
    })?;

    let elapsed = reported["elapsed_ns"]
        .as_u64()
        .map(Duration::from_nanos)
        .ok_or_else(|| format!("the stdin reply reported no elapsed time: {reported}"))?;

    ensure(elapsed < STDIN_EOF_BOUND, || {
        format!("reading STDIN took {elapsed:?}, over {STDIN_EOF_BOUND:?}: {reported}")
    })?;

    let (status, body) = get(address, "/?case=ping").await?;

    ensure(status == 200 && body == b"pong", || {
        format!(
            "the request after the STDIN read answered {status}: {}",
            String::from_utf8_lossy(&body)
        )
    })
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

/// One application and one runtime bundle, served by one worker so every case
/// reaches the same process.
struct Fixture {
    _temp: TempDir,
    application_root: PathBuf,
    runtime_root: PathBuf,
    fingerprint: String,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new()?;
        let application_root = temp.path().join("application");
        let runtime_root = temp.path().join("runtime");

        write_application(&application_root)?;

        let fingerprint = write_runtime_bundle(&runtime_root, &env::current_exe()?)?;

        Ok(Self {
            _temp: temp,
            application_root,
            runtime_root,
            fingerprint,
        })
    }

    async fn start(&self) -> Result<RunningServer, Box<dyn Error>> {
        let bundle = RuntimeBundle::load(&self.runtime_root)?;
        let runtime = RuntimeIdentity::new(PHP_VERSION, self.fingerprint.clone())?;
        let autoload = fork_boot_autoload();
        let autoload = autoload
            .to_str()
            .ok_or("the fork boot fixture path is not UTF-8")?;
        let mut environment = EnvironmentBuilder::new();

        environment.add_values(
            EnvironmentSource::named("test"),
            [(FORK_BOOT_ENV, autoload)],
        )?;

        let application =
            App::discover(&self.application_root)?.into_plan(environment.build(), runtime);
        let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .startup_timeout(STARTUP_TIMEOUT)
            .build()?;

        Ok(ripht::serve(application, bundle)
            .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .pool(pool)
            .extensions(&extensions())
            .start()
            .await?)
    }
}

fn fork_boot_autoload() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/floor_serve/autoload.php")
}

fn write_application(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::write(
        root.join("composer.json"),
        r#"{"name":"ripht/engine-floor-serve-test"}"#,
    )?;
    fs::write(root.join("public/index.php"), APPLICATION)
}

/// The application: one front controller, one case per `case` query value.
const APPLICATION: &str = r#"<?php

declare(strict_types=1);

function floor_read_exact(int $handle, int $length): ?string
{
    $buffer = '';

    while (strlen($buffer) < $length) {
        $read = ripht_fd_read($handle, $length - strlen($buffer));

        if (($read['ok'] ?? false) !== true || $read['data'] === '') {
            return null;
        }

        $buffer .= $read['data'];
    }

    return $buffer;
}

/**
 * @return array<string, mixed>
 */
function floor_fork_round_trip(): array
{
    $run = ripht_process_run();

    if (($run['ok'] ?? false) !== true) {
        return ['run' => $run];
    }

    $init = 'floor-serve-init-' . bin2hex(random_bytes(4));
    $frame = pack('N', strlen($init)) . $init;

    while ($frame !== '') {
        $written = ripht_fd_write($run['handle'], $frame);

        if (($written['ok'] ?? false) !== true) {
            return ['run' => $run, 'write' => $written];
        }

        $frame = substr($frame, $written['written']);
    }

    $prefix = floor_read_exact($run['handle'], 4);
    $reply = $prefix === null ? null : floor_read_exact($run['handle'], unpack('N', $prefix)[1]);

    ripht_fd_close($run['handle']);
    pcntl_waitpid($run['pid'], $status);

    return [
        'run' => ['ok' => true],
        'init' => $init,
        'reply' => $reply === null ? null : json_decode($reply, true),
        'child_exit' => pcntl_wexitstatus($status),
    ];
}

switch ($_GET['case'] ?? '') {
    case 'fork':
        echo json_encode(floor_fork_round_trip());
        break;
    case 'ping':
        echo 'pong';
        break;
    case 'extension_dir':
        echo ini_get('extension_dir');
        break;
    case 'open_then_fatal':
        $pair = ripht_fd_socketpair();
        echo "handle={$pair['write']};\n";
        flush();
        ripht_test_undefined_function_for_a_fatal();
        break;
    case 'write':
        echo json_encode(ripht_fd_write((int) $_GET['handle'], 'x'));
        break;
    case 'reactor_scope':
        echo json_encode(ripht_reactor_close('bad'));
        break;
    case 'sigpipe':
        echo json_encode(['sigpipe_ignored' => ripht_test_sigpipe_ignored()]);
        break;
    case 'signals':
        echo json_encode(ripht_test_signal_dispositions());
        break;
    case 'input':
        $input = file_get_contents('php://input');
        echo json_encode([
            'length' => $input === false ? null : strlen($input),
            'sha256' => $input === false ? null : hash('sha256', $input),
        ]);
        break;
    case 'stdin':
        $started = hrtime(true);
        $read = fread(STDIN, 8192);
        $eof = feof(STDIN);
        $elapsed = hrtime(true) - $started;
        echo json_encode([
            'read_hex' => $read === false ? null : bin2hex($read),
            'eof' => $eof,
            'elapsed_ns' => $elapsed,
        ]);
        break;
    default:
        http_response_code(404);
}
"#;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Sends one `GET` and returns the status and decoded body.
async fn get(address: SocketAddr, path: &str) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let reply = within(REQUEST_BOUND, path, request(address, path)).await??;

    Ok((status_of(&reply)?, response_body(&reply)?))
}

/// Sends one `POST` of `body` and returns the status and decoded body.
async fn post(
    address: SocketAddr,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );

        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;

        let mut reply = Vec::new();

        stream.read_to_end(&mut reply).await?;

        Ok::<_, io::Error>(reply)
    };
    let reply = within(REQUEST_BOUND, path, exchange).await??;

    Ok((status_of(&reply)?, response_body(&reply)?))
}

/// The status code of a raw HTTP/1.1 response.
fn status_of(reply: &[u8]) -> Result<u16, Box<dyn Error>> {
    reply
        .get(9..12)
        .and_then(|digits| std::str::from_utf8(digits).ok())
        .and_then(|digits| digits.parse::<u16>().ok())
        .ok_or_else(|| format!("no status line: {}", String::from_utf8_lossy(reply)).into())
}

/// A body that opens with a well-formed worker frame, a big-endian `u32`
/// length and its JSON payload, carries a second one midway, and fills the rest
/// with every byte value in turn.
fn frame_shaped_body() -> Vec<u8> {
    let payload = br#"{"kind":"request","id":1,"method":"GET","path":"/"}"#;
    let length = u32::try_from(payload.len()).expect("the payload length fits a frame header");
    let mut frame = length.to_be_bytes().to_vec();

    frame.extend_from_slice(payload);

    let mut body = frame.clone();

    while body.len() < INPUT_BODY_LENGTH {
        if body.len() == INPUT_BODY_LENGTH / 2 {
            body.extend_from_slice(&frame);
        }

        body.push(body.len().to_le_bytes()[0]);
    }

    body
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Sends one `GET` that must answer 200 with a JSON body, and parses it.
async fn get_json(address: SocketAddr, path: &str) -> Result<Value, Box<dyn Error>> {
    let (status, body) = get(address, path).await?;

    if status != 200 {
        return Err(format!(
            "{path} answered {status}: {}",
            String::from_utf8_lossy(&body)
        )
        .into());
    }

    serde_json::from_slice(&body)
        .map_err(|error| format!("{path}: {error}: {}", String::from_utf8_lossy(&body)).into())
}

/// Runs `future` and fails with a timeout error naming `what` after `bound`.
async fn within<T>(bound: Duration, what: &str, future: impl Future<Output = T>) -> io::Result<T> {
    tokio::time::timeout(bound, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what} did not finish within {bound:?}"),
        )
    })
}

fn ensure(condition: bool, message: impl FnOnce() -> String) -> CaseResult {
    if condition {
        return Ok(());
    }

    Err(message().into())
}
