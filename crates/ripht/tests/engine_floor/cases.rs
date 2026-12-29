//! The engine floor cases, and the driver that runs each in a fresh process.
//!
//! This binary runs without the libtest harness. With no case selected it is the
//! driver: it runs every case in a fresh subprocess of itself, because the engine
//! starts once per process, and exits nonzero when any case fails. A case process
//! calls `EngineProcess::enter` first, so a PHP child it spawns (this same binary)
//! boots from inside `enter` and never reaches the case code.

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
use std::sync::Arc;
use std::time::{Duration, Instant};

use ripht::Engine;
use ripht::PhpValue;
use ripht::advanced::execution::native::{ArgInfo, NativeType};
use ripht::advanced::execution::{
    BufferedResponseSink, CompileTransform, Compiled, ExecutionControl, ExecutionOptions,
    SapiConfig,
};
use ripht::advanced::extension::{
    ChildBoot, DuplexSocket, EngineProcess, EngineProcessError, FingerprintSecret,
    RuntimeFloorExtension,
};
use ripht::execution::{CliRequest, WebRequest};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use serde_json::Value;

/// Selects the case a subprocess runs.
const CASE_ENV: &str = "RIPHT_TEST_FLOOR_CASE";

/// The preamble layout version this build speaks (`floor/children.rs` `VERSION`).
const PREAMBLE_VERSION: u8 = 7;

/// Names the file the duplex handler writes when its peer closes.
const MARKER_ENV: &str = "RIPHT_TEST_FLOOR_MARKER";

/// The duplex endpoint whose handler writes the marker file on EOF.
const EOF_ENDPOINT: &str = "eof-marker";

/// The duplex endpoint whose handler remains alive after its peer closes.
const LINGER_ENDPOINT: &str = "linger-after-eof";

/// How long one case subprocess may run.
const CASE_BOUND: Duration = Duration::from_secs(60);

/// How long `shutdown` waits for duplex handlers.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A key file secret longer than HMAC's block size, so a child receives it as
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
        "process_run_refuses_without_a_child_boot",
        process_run_refuses_without_a_child_boot,
    ),
    #[cfg(unix)]
    (
        "a_child_boot_names_the_path_it_cannot_resolve",
        a_child_boot_names_the_path_it_cannot_resolve,
    ),
    (
        "every_optional_parameter_has_a_default",
        every_optional_parameter_has_a_default,
    ),
    (
        "wrong_arguments_throw_what_php_throws",
        wrong_arguments_throw_what_php_throws,
    ),
    (
        "only_names_that_are_not_utf8_throw",
        only_names_that_are_not_utf8_throw,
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
        "child_environ_has_no_child_markers",
        child_environ_has_no_child_markers,
    ),
    #[cfg(unix)]
    (
        "child_environ_has_no_child_markers_and_no_secret",
        child_environ_has_no_child_markers_and_no_secret,
    ),
    (
        "the_secret_crosses_out_of_band",
        the_secret_crosses_out_of_band,
    ),
    (
        "a_child_binds_its_own_closure_native",
        a_child_binds_its_own_closure_native,
    ),
    (
        "shutdown_closes_duplex_handles_before_exit",
        shutdown_closes_duplex_handles_before_exit,
    ),
    (
        "shutdown_by_spends_only_the_absolute_deadline",
        shutdown_by_spends_only_the_absolute_deadline,
    ),
    (
        "a_second_enter_is_refused_and_the_natives_keep_the_first_floor",
        a_second_enter_is_refused_and_the_natives_keep_the_first_floor,
    ),
    #[cfg(unix)]
    (
        "capability_scope_issues_for_the_floor_natives",
        capability_scope_issues_for_the_floor_natives,
    ),
    #[cfg(unix)]
    ("start_ignores_sigpipe", start_ignores_sigpipe),
    ("child_inherits_the_host_ini", child_inherits_the_host_ini),
    (
        "child_of_a_host_with_no_ini_gets_the_defaults",
        child_of_a_host_with_no_ini_gets_the_defaults,
    ),
    (
        "child_keeps_a_host_time_limit",
        child_keeps_a_host_time_limit,
    ),
    (
        "child_refuses_ini_php_cannot_hold",
        child_refuses_ini_php_cannot_hold,
    ),
    (
        "oversized_ini_refuses_at_start",
        oversized_ini_refuses_at_start,
    ),
    (
        "oversized_ini_refuses_a_later_child_boot",
        oversized_ini_refuses_a_later_child_boot,
    ),
    (
        "compile_transforms_refuse_at_start",
        compile_transforms_refuse_at_start,
    ),
    (
        "compile_transforms_refuse_a_later_child_boot",
        compile_transforms_refuse_a_later_child_boot,
    ),
    (
        "grandchild_inherits_the_same_ini",
        grandchild_inherits_the_same_ini,
    ),
    (
        "child_runs_a_prepend_that_php_ini_set",
        child_runs_a_prepend_that_php_ini_set,
    ),
    (
        "child_loads_the_working_directory_php_ini_when_the_host_does",
        child_loads_the_working_directory_php_ini_when_the_host_does,
    ),
    (
        "prepend_keeps_its_own_global_p",
        prepend_keeps_its_own_global_p,
    ),
    (
        "child_does_not_inherit_ini_set",
        child_does_not_inherit_ini_set,
    ),
    (
        "child_with_a_missing_prepend_exits_fatal",
        child_with_a_missing_prepend_exits_fatal,
    ),
    (
        "a_child_without_its_entry_says_what_is_missing",
        a_child_without_its_entry_says_what_is_missing,
    ),
    (
        "an_autoload_returning_false_still_boots",
        an_autoload_returning_false_still_boots,
    ),
    (
        "an_autoload_the_prepend_included_still_boots",
        an_autoload_the_prepend_included_still_boots,
    ),
    #[cfg(unix)]
    (
        "a_child_loses_no_output_to_a_slow_reader",
        a_child_loses_no_output_to_a_slow_reader,
    ),
    #[cfg(unix)]
    (
        "a_process_a_preload_script_starts_holds_no_socket",
        a_process_a_preload_script_starts_holds_no_socket,
    ),
    (
        "a_broken_autoload_stays_fatal",
        a_broken_autoload_stays_fatal,
    ),
    (
        "a_child_without_its_entry_sends_no_reply",
        a_child_without_its_entry_sends_no_reply,
    ),
    (
        "a_child_exits_with_what_its_entry_returns",
        a_child_exits_with_what_its_entry_returns,
    ),
    (
        "a_child_that_ended_frees_its_place_before_it_is_reaped",
        a_child_that_ended_frees_its_place_before_it_is_reaped,
    ),
    (
        "a_nested_child_has_its_parents_limit",
        a_nested_child_has_its_parents_limit,
    ),
    (
        "any_number_of_children_run_without_a_limit",
        any_number_of_children_run_without_a_limit,
    ),
    (
        "children_start_in_the_directory_php_started_in",
        children_start_in_the_directory_php_started_in,
    ),
    (
        "a_wait_ends_at_the_execution_time_limit",
        a_wait_ends_at_the_execution_time_limit,
    ),
    (
        "a_poll_ends_at_the_hosts_deadline",
        a_poll_ends_at_the_hosts_deadline,
    ),
    #[cfg(unix)]
    (
        "a_forked_copy_leaves_the_children_of_its_parent_running",
        a_forked_copy_leaves_the_children_of_its_parent_running,
    ),
    #[cfg(unix)]
    (
        "a_forked_copy_leaves_the_waits_of_its_parent_alone",
        a_forked_copy_leaves_the_waits_of_its_parent_alone,
    ),
    (
        "a_child_runs_the_program_of_its_parent_after_an_update",
        a_child_runs_the_program_of_its_parent_after_an_update,
    ),
];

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

fn linger_after_eof(endpoint: DuplexSocket) {
    let mut sink = Vec::new();

    if let Ok(mut stream) = endpoint.into_std() {
        let _ = stream.read_to_end(&mut sink);
    }

    std::thread::sleep(Duration::from_secs(3));
}

/// Declares `Duplex` and serves [`EOF_ENDPOINT`].
struct EofMarker;

impl Extension for EofMarker {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("floor-test-eof").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let mut duplex = registry.duplex()?;

        duplex.register(EOF_ENDPOINT, mark_on_eof)?;
        duplex.register(LINGER_ENDPOINT, linger_after_eof)
    }
}

static OWNED_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::String, 0)];

/// Declares `PhpNative` and registers `floor_test_owned()`, a closure native that
/// returns a value naming the process that built it.
struct OwnedNative;

impl Extension for OwnedNative {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("floor-test-owned").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let built_by = format!("owned-{}", std::process::id());

        // SAFETY: `OWNED_ARGINFO` is a static holding one
        // `ArgInfo::return_type` row.
        unsafe {
            registry
                .php()?
                .register_function(c"floor_test_owned", &OWNED_ARGINFO, 0, move |_| {
                    Ok(PhpValue::from(built_by.as_str()))
                })
        }
    }
}

/// The endpoint only the second, refused set registers.
const SECOND_ENDPOINT: &str = "second-only";

/// Declares `Duplex` and serves [`SECOND_ENDPOINT`].
struct SecondEndpoint;

impl Extension for SecondEndpoint {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("floor-test-second").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.duplex()?.register(SECOND_ENDPOINT, drop)
    }
}

fn extensions() -> RegisteredExtensions {
    ExtensionSet::default()
        .add(RuntimeFloorExtension)
        .add(EofMarker)
        .add(OwnedNative)
        .build()
        .expect("the test extension set builds")
}

pub(super) fn main() -> ExitCode {
    let case = env::var(CASE_ENV).ok();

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
    let mut failed = 0;

    for (name, _) in CASES {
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
    // A piped stdin, held open until the case ends, so a PHP child that inherited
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/child_boot/autoload.php")
}

fn boot_error_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/child_boot_errors")
        .join(name)
}

fn cli_config() -> SapiConfig {
    SapiConfig::new()
        .sapi_name("cli")
        .ini_entry("max_execution_time", "0")
}

/// Runs inline PHP and returns its output parsed as JSON.
fn run_json(code: &str) -> Result<Value, Box<dyn Error>> {
    let result = Engine::execute_cli(CliRequest::new().build_inline(code))?;
    let body = result.text();

    serde_json::from_str(&body).map_err(|error| format!("{error}: {body}").into())
}

/// The parent side of one PHP child: run, send one init frame, read one reply, reap.
/// `needle` is sent in the init frame for the child's environment scan.
fn child_round_trip(needle: &str) -> Result<Value, Box<dyn Error>> {
    child_round_trip_with(needle, false, "")
}

/// [`child_round_trip`] with the child asked to start one of its own when `nested`,
/// and `pre` run as PHP in the parent first.
fn child_round_trip_with(needle: &str, nested: bool, pre: &str) -> Result<Value, Box<dyn Error>> {
    let code = r#"
        PRE_CODE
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
        $init = json_encode(['body' => $body, 'fp' => $mint['fp'] ?? '', 'needle' => hex2bin('NEEDLE_HEX'), 'nested' => NESTED_BOOL]);
        $frame = pack('N', strlen($init)) . $init;
        $wrote = true;
        while ($frame !== '') {
            $written = ripht_fd_write($run['handle'], $frame);
            if (($written['ok'] ?? false) !== true) {
                // A child that already exited (a failing prepend) refuses the write.
                $wrote = false;
                break;
            }
            $frame = substr($frame, $written['written']);
        }
        $prefix = $wrote ? floor_read_exact($run['handle'], 4) : null;
        $reply = $prefix === null ? null : floor_read_exact($run['handle'], unpack('N', $prefix)[1]);
        $reaped = ripht_process_reap($run['pid']);
        ob_start();
        phpinfo(INFO_GENERAL);
        $info = (string) ob_get_clean();
        $parent_ini = [
            'sapi' => PHP_SAPI,
            'php_binary' => PHP_BINARY,
            'server_software' => $_SERVER['SERVER_SOFTWARE'] ?? null,
            'server_api' => preg_match('/Server API\\s*(?:=>|<\\/td><td class="v">)\\s*([^<\\n]*)/', $info, $m) === 1 ? trim($m[1]) : null,
        ];
        foreach (['auto_prepend_file', 'memory_limit', 'display_errors', 'html_errors', 'max_execution_time'] as $name) {
            $parent_ini[$name] = ini_get($name);
        }
        $parent_ini['max_execution_time_startup'] = ini_get_all(null, true)['max_execution_time']['global_value'];
        echo json_encode([
            'parent_ini' => $parent_ini,
            'run' => ['ok' => true],
            'init' => base64_encode($init),
            'parent_mint' => $mint,
            'reply' => $reply === null ? null : json_decode($reply, true),
            'child_exit' => $reaped['exit'] ?? $reaped,
        ]);
    "#
    .replace("NEEDLE_HEX", &hex(needle.as_bytes()))
    .replace("NESTED_BOOL", if nested { "true" } else { "false" })
    .replace("PRE_CODE", pre);

    run_json(&code)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Starts an engine that can start PHP children: child boot, `secret`, and a `cli` engine.
fn start_with_children(process: &EngineProcess, secret: FingerprintSecret) -> CaseResult {
    start_with_children_and(process, secret, cli_config())
}

/// Starts an engine that can start PHP children, and whose host configuration is `config`.
fn start_with_children_and(
    process: &EngineProcess,
    secret: FingerprintSecret,
    config: SapiConfig,
) -> CaseResult {
    process.child_boot(ChildBoot::new(fixture_autoload(), "TestChild\\Entry::main"))?;
    process.fingerprint_secret(secret)?;
    process.start(config)?;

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

/// Without a child boot, the refusal says how to name the method a child runs.
fn process_run_refuses_without_a_child_boot(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let refusal = run_json("echo json_encode(ripht_process_run());")?;
    let message = "no method is set for PHP children to run: pass --child-entry 'Namespace\\Class::method' to ripht, or pass ChildBoot::new(autoload, \"Namespace\\\\Class::method\") to App::children() or EngineProcess::child_boot()";

    ensure(
        refusal["reason"] == "child_boot_unavailable" && refusal["message"] == message,
        || format!("unexpected refusal: {refusal}"),
    )
}

#[cfg(unix)]
fn a_child_boot_names_the_path_it_cannot_resolve(process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    env::set_current_dir(directory.path())?;
    directory.close()?;
    let missing = env::current_dir().expect_err("the working directory is gone");

    let error = process
        .child_boot(ChildBoot::new("autoload.php", "TestChild\\Entry::main"))
        .expect_err("a relative path needs a working directory");

    let text = format!("child boot: no absolute path for autoload.php: {missing}");
    ensure(error.to_string() == text, || format!("unexpected: {error}"))
}

/// PHP reads each native's required count from its own table row, so an optional
/// parameter needs a default there for reflection and named arguments.
fn every_optional_parameter_has_a_default(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let natives = run_json(
        r#"$natives = array_filter(
    get_defined_functions()['internal'],
    static fn (string $name): bool => str_starts_with($name, 'ripht_'),
);
$optional = [];
foreach ($natives as $name) {
    $function = new ReflectionFunction($name);
    if ($function->getNumberOfRequiredParameters() > $function->getNumberOfParameters()) {
        $optional["$name()"] = 'more required than declared';
    }
    foreach ($function->getParameters() as $parameter) {
        if (!$parameter->isOptional()) {
            continue;
        }
        $optional["$name(\${$parameter->getName()})"] = $parameter->isDefaultValueAvailable()
            ? $parameter->getDefaultValue()
            : 'no default';
    }
}
echo json_encode(['count' => count($natives), 'optional' => $optional]);"#,
    )?;

    ensure(
        natives
            == serde_json::json!({
                "count": 27,
                "optional": {
                    "ripht_reactor_wait($timeout_ns)": null,
                    "ripht_fd_poll($timeout_ns)": null,
                    "ripht_process_run($options)": [],
                },
            }),
        || format!("unexpected parameters: {natives}"),
    )
}

/// A wrong, missing or extra argument throws what a PHP function with the same
/// parameter throws, and the caller's `strict_types` decides what is converted.
fn wrong_arguments_throw_what_php_throws(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let outcomes = run_json(
        r#"$calls = <<<'CALLS'
return [
    'int' => [fn () => ripht_fd_read('x', 10), fn () => intdiv('x', 10)],
    'int as a string' => [fn () => ripht_fd_read('5', 10), fn () => intdiv('5', 10)],
    'missing' => [fn () => ripht_fd_read(1), fn () => intdiv(1)],
    'extra' => [fn () => ripht_fd_read(1, 10, 1), fn () => intdiv(1, 10, 1)],
    'string' => [fn () => ripht_duplex_open([]), fn () => strlen([])],
    'string as an int' => [fn () => ripht_duplex_open(5), fn () => strlen(5)],
    'bool' => [fn () => ripht_fd_arm(1, [], true), fn () => var_export(1, [])],
    '?int' => [fn () => ripht_fd_poll('x'), fn () => mt_srand('x')],
    'array' => [fn () => ripht_process_run('x'), fn () => array_sum('x')],
];
CALLS;
$outcome = static function (Closure $call): string {
    try {
        $call();
    } catch (Throwable $error) {
        return get_class($error) . ': ' . $error->getMessage();
    }

    return 'accepted';
};
$unnamed = static fn (string $outcome): string => preg_replace('/\w+\(\)|\(\$\w+\)/', '', $outcome);
$different = [];
foreach (['', 'declare(strict_types=1);'] as $types) {
    foreach (eval($types . $calls) as $case => [$ripht, $php]) {
        [$ripht, $php] = [$outcome($ripht), $outcome($php)];
        if ($unnamed($ripht) !== $unnamed($php)) {
            $different["$types $case"] = [$ripht, $php];
        }
    }
}
$uncounted = [];
foreach (get_defined_functions()['internal'] as $name) {
    if (str_starts_with($name, 'ripht_')) {
        $arguments = array_fill(0, (new ReflectionFunction($name))->getNumberOfParameters() + 1, null);
        $ended = $outcome(fn () => $name(...$arguments));
        if (!str_starts_with($ended, "ArgumentCountError: $name() expects ")) {
            $uncounted[$name] = $ended;
        }
    }
}
echo json_encode([
    'named' => $outcome(fn () => ripht_fd_read('x', 10)),
    'different' => $different,
    'uncounted' => $uncounted,
]);"#,
    )?;

    ensure(
        outcomes
            == serde_json::json!({
                "named": "TypeError: ripht_fd_read(): Argument #1 ($handle) must be of type int, string given",
                "different": [],
                "uncounted": [],
            }),
        || format!("unexpected outcomes: {outcomes:#}"),
    )
}

/// A name the program chose throws `ValueError` when it is not UTF-8. A token or a
/// fingerprint is a value to check, so it is refused as any other wrong one.
fn only_names_that_are_not_utf8_throw(process: EngineProcess) -> CaseResult {
    process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;
    process.start(cli_config())?;

    let outcomes = run_json(
        r#"$outcome = static function (Closure $call): string {
    try {
        return $call()['reason'] ?? 'accepted';
    } catch (Throwable $error) {
        return get_class($error) . ': ' . $error->getMessage();
    }
};
$names = [
    'endpoint' => fn () => ripht_duplex_open("\xff"),
    'job' => fn () => ripht_offload_call("\xff", ''),
    'host' => fn () => ripht_net_connect("\xff", 80, false),
    'waiter' => fn () => ripht_reactor_wait("\xff"),
    'sender' => fn () => ripht_reactor_notify("\xff"),
    'watched' => fn () => ripht_reactor_watch("\xff", 1),
    'unwatched' => fn () => ripht_reactor_unwatch("\xff", ''),
    'worked' => fn () => ripht_reactor_consume_work("\xff", ''),
    'closed' => fn () => ripht_reactor_close("\xff"),
];
$checked = [
    'watch token' => fn (string $token) => ripht_reactor_unwatch('waiter', $token),
    'work token' => fn (string $token) => ripht_reactor_consume_work('waiter', $token),
    'fingerprint' => fn (string $fp) => ripht_fingerprint_verify('body', $fp),
];
echo json_encode([
    'names' => array_map($outcome, $names),
    'checked' => array_map(fn (Closure $call) => [
        $outcome(fn () => $call("\xff")) => $outcome(fn () => $call('wrong')),
    ], $checked),
]);"#,
    )?;
    let refused = |outcome: &str| serde_json::json!({ outcome: outcome });
    let token = if cfg!(unix) {
        "wrong_thread"
    } else {
        "unsupported_platform"
    };

    ensure(
        outcomes
            == serde_json::json!({
                "names": {
                    "endpoint": "ValueError: ripht_duplex_open(): Argument #1 ($endpoint) must be valid UTF-8",
                    "job": "ValueError: ripht_offload_call(): Argument #1 ($job) must be valid UTF-8",
                    "host": "ValueError: ripht_net_connect(): Argument #1 ($host) must be valid UTF-8",
                    "waiter": "ValueError: ripht_reactor_wait(): Argument #1 ($waiter) must be valid UTF-8",
                    "sender": "ValueError: ripht_reactor_notify(): Argument #1 ($sender) must be valid UTF-8",
                    "watched": "ValueError: ripht_reactor_watch(): Argument #1 ($waiter) must be valid UTF-8",
                    "unwatched": "ValueError: ripht_reactor_unwatch(): Argument #1 ($waiter) must be valid UTF-8",
                    "worked": "ValueError: ripht_reactor_consume_work(): Argument #1 ($waiter) must be valid UTF-8",
                    "closed": "ValueError: ripht_reactor_close(): Argument #1 ($handle) must be valid UTF-8",
                },
                "checked": {
                    "watch token": refused(token),
                    "work token": refused(token),
                    "fingerprint": refused("fingerprint_invalid"),
                },
            }),
        || format!("unexpected outcomes: {outcomes:#}"),
    )
}

/// The child's first frame is byte-for-byte the parent's init frame: the preamble
/// ahead of it on the same stream was consumed by the child's Rust, exactly.
fn preamble_is_consumed_before_php_reads(process: EngineProcess) -> CaseResult {
    start_with_children(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = child_round_trip("")?;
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
    body.push(PREAMBLE_VERSION + 1);
    body.extend_from_slice(&u32::try_from(autoload.len())?.to_be_bytes());
    body.extend_from_slice(autoload);
    body.extend_from_slice(&[0; 4]);
    let entry = b"TestChild\\Entry::main";
    body.extend_from_slice(&u32::try_from(entry.len())?.to_be_bytes());
    body.extend_from_slice(entry);
    // No limit, and no secret.
    body.extend_from_slice(&[0; 8]);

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

/// A current-version preamble requiring `autoload`, with no secret, no flags, no
/// names, `entries` as the INI, and no defaults below php.ini.
fn crafted_preamble(autoload: &Path, entries: &[(&str, &str)]) -> Result<Vec<u8>, Box<dyn Error>> {
    let autoload = autoload.as_os_str().as_encoded_bytes();
    let mut body = Vec::new();

    body.extend_from_slice(b"RPF");
    body.push(PREAMBLE_VERSION);
    body.extend_from_slice(&u32::try_from(autoload.len())?.to_be_bytes());
    body.extend_from_slice(autoload);
    body.extend_from_slice(&[0; 4]);
    let entry = b"TestChild\\Entry::main";
    body.extend_from_slice(&u32::try_from(entry.len())?.to_be_bytes());
    body.extend_from_slice(entry);
    // No limit, and no secret.
    body.extend_from_slice(&[0; 8]);
    // Flags, then five empty strings (ini_path, executable_location, pretty_name,
    // server_software, the compile transforms), then the entries.
    body.push(0);

    for _ in 0..5 {
        body.extend_from_slice(&0_u32.to_be_bytes());
    }

    body.extend_from_slice(&u32::try_from(entries.len())?.to_be_bytes());

    for (key, value) in entries {
        for field in [key, value] {
            body.extend_from_slice(&u32::try_from(field.len())?.to_be_bytes());
            body.extend_from_slice(field.as_bytes());
        }
    }

    body.extend_from_slice(&0_u32.to_be_bytes());

    let mut frame = u32::try_from(body.len())?.to_be_bytes().to_vec();

    frame.extend_from_slice(&body);

    Ok(frame)
}

/// Spawns this binary as a PHP child over a socketpair carrying `preamble`, then
/// closes the parent end so the child sees EOF after it.
#[cfg(unix)]
fn spawn_crafted_child(preamble: &[u8]) -> Result<Finished, Box<dyn Error>> {
    let (child, parent) = start_crafted_child(preamble, Stdio::piped())?;

    drop(parent);

    Ok(wait_bounded(child, CASE_BOUND)?)
}

/// Starts the child of [`spawn_crafted_child`] and returns the parent's end open.
#[cfg(unix)]
fn start_crafted_child(
    preamble: &[u8],
    stdout: Stdio,
) -> Result<(Child, UnixStream), Box<dyn Error>> {
    use std::io::Write;

    let (mut parent, child_end) = UnixStream::pair()?;

    clear_cloexec(&child_end)?;
    parent.write_all(preamble)?;

    let child = Command::new(env::current_exe()?)
        .env("RIPHT_CHILD_PROCESS", "1")
        .env("RIPHT_CHILD_FD", child_end.as_raw_fd().to_string())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()?;

    drop(child_end);

    Ok((child, parent))
}

/// Spawns this binary as a PHP child over a loopback pair carrying `preamble`,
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
        .env("RIPHT_CHILD_PROCESS", "1")
        .env("RIPHT_CHILD_FD", raw.to_string())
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
    start_with_children(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["stdin_is_dev_null"] == true, || {
        format!("child stdin is not /dev/null: {reply}")
    })
}

/// No child marker survives into the child's environment.
fn child_environ_has_no_child_markers(process: EngineProcess) -> CaseResult {
    start_with_children(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    for field in ["marker_absent", "fd_absent"] {
        ensure(reply[field] == true, || {
            format!("{field} is false: {reply}")
        })?;
    }

    Ok(())
}

/// No child marker survives into the child's environment, and the key — a
/// known key-file secret here — appears in no name or value of it, nor in the
/// root's.
#[cfg(unix)]
fn child_environ_has_no_child_markers_and_no_secret(process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let key_path = directory.path().join("fingerprint.key");

    fs::write(&key_path, LONG_KEY)?;
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;

    let secret = FingerprintSecret::from_key_file(&key_path)?.ok_or("key file missing")?;

    start_with_children(&process, secret)?;

    let needle = std::str::from_utf8(LONG_KEY)?;
    let round_trip = child_round_trip(needle)?;
    let reply = child_reply(&round_trip)?;

    for field in ["marker_absent", "fd_absent"] {
        ensure(reply[field] == true, || {
            format!("{field} is false: {reply}")
        })?;
    }

    ensure(reply["needle_in_environ"] == false, || {
        format!("the key is in the child environment: {reply}")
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
    start_with_children(&process, FingerprintSecret::ephemeral()?)?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["verify"]["ok"] == true, || {
        format!("the parent's wire does not verify in the child: {reply}")
    })?;
    ensure(
        reply["mint"]["fp"] == round_trip["parent_mint"]["fp"],
        || format!("child and parent mint differently: {round_trip}"),
    )
}

/// A PHP child builds its own extension set, so its closure native is bound to the
/// closure the child built, not to the parent's.
fn a_child_binds_its_own_closure_native(process: EngineProcess) -> CaseResult {
    start_with_children(&process, FingerprintSecret::ephemeral()?)?;

    let parent = run_json("echo json_encode(floor_test_owned());")?;
    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;
    let child_pid = &reply["pid"];

    ensure(parent == format!("owned-{}", std::process::id()), || {
        format!("the parent's closure returned {parent}")
    })?;
    ensure(
        child_pid.is_u64() && reply["owned"] == format!("owned-{child_pid}"),
        || format!("the child's closure returned {reply}"),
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

/// `shutdown_by` closes the PHP end, but a handler that stays alive after EOF can
/// consume only the time left before the one absolute deadline. Consuming the
/// process must not add `Drop`'s one-second grace afterward.
fn shutdown_by_spends_only_the_absolute_deadline(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let opened = run_json(&format!(
        "echo json_encode(ripht_duplex_open('{LINGER_ENDPOINT}'));"
    ))?;

    ensure(opened["ok"] == true, || format!("open refused: {opened}"))?;

    let started = Instant::now();
    process.shutdown_by(started + Duration::from_millis(50));
    let elapsed = started.elapsed();

    ensure(elapsed >= Duration::from_millis(25), || {
        format!("shutdown returned before waiting on the live handler: {elapsed:?}")
    })?;
    ensure(elapsed < Duration::from_secs(1), || {
        format!("shutdown added `Drop`'s grace after the absolute deadline: {elapsed:?}")
    })
}

/// A second `enter` with a set of its own floor is refused, and the natives keep
/// the first floor: they open the first set's endpoint, refuse the second set's,
/// and the first process's `shutdown` closes the handle they opened.
fn a_second_enter_is_refused_and_the_natives_keep_the_first_floor(
    process: EngineProcess,
) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let marker = directory.path().join("eof.marker");

    // SAFETY: this case process is single-threaded here: no duplex handler has been
    // spawned yet, and nothing else reads the environment concurrently.
    unsafe {
        env::set_var(MARKER_ENV, &marker);
    }

    let second = ExtensionSet::default()
        .add(RuntimeFloorExtension)
        .add(SecondEndpoint)
        .build()?;

    ensure(
        matches!(
            EngineProcess::enter(second),
            Err(EngineProcessError::AlreadyEntered)
        ),
        || "a second enter was not refused".to_string(),
    )?;

    process.start(cli_config())?;

    let opened = run_json(&format!(
        "echo json_encode(['first' => ripht_duplex_open('{EOF_ENDPOINT}'), 'second' => ripht_duplex_open('{SECOND_ENDPOINT}')]);"
    ))?;

    ensure(opened["first"]["ok"] == true, || {
        format!("the first set's endpoint was refused: {opened}")
    })?;
    ensure(opened["second"]["reason"] == "unknown_endpoint", || {
        format!("the second set's endpoint responded: {opened}")
    })?;

    process.shutdown(SHUTDOWN_GRACE);

    ensure(marker.exists(), || {
        "the first floor's shutdown left the natives' handle open".to_string()
    })
}

#[cfg(unix)]
fn capability_scope_issues_for_the_floor_natives(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let sender = {
        let scope = process.capability_scope()?;
        let (sender, receiver) = scope.create_channel()?;
        let encoded = serde_json::to_string(&sender)?;
        let notified = run_json(&format!(
            "echo json_encode(ripht_reactor_notify({encoded}));"
        ))?;

        ensure(
            notified["ok"] == true && notified["status"] == "signaled",
            || format!("the floor native refused its process scope handle: {notified}"),
        )?;
        scope.close(&receiver)?;
        sender
    };

    let _next = process.capability_scope()?;
    let encoded = serde_json::to_string(&sender)?;
    let stale = run_json(&format!(
        "echo json_encode(ripht_reactor_notify({encoded}));"
    ))?;

    ensure(stale["reason"] == "stale_handle", || {
        format!("a handle from the previous execution was not stale: {stale}")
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

/// An `auto_prepend_file` that is a name, not a file: a `data:` URI whose body is
/// `<?php const RIPHT_TEST_PREPENDED = 'virtual';`, percent-encoded so the INI parse
/// sees no special character. It stands in for a host's compile-hook name; opening
/// it as a path would fail.
const VIRTUAL_PREPEND: &str =
    "data://text/plain,%3C%3Fphp%20const%20RIPHT_TEST_PREPENDED%20%3D%20%27virtual%27%3B";

/// A `data:` prepend that records whether a global `$p` existed before it ran, then
/// defines its own `$p`: `<?php $seen = isset($p) ? 'leak' : 'clean'; $p = 'mine';`.
const GLOBAL_P_PREPEND: &str = "data://text/plain,%3C%3Fphp%20%24seen%20%3D%20isset%28%24p%29%20%3F%20%27leak%27%20%3A%20%27clean%27%3B%20%24p%20%3D%20%27mine%27%3B";

/// What the child's `ini_get` returned for each name the fixture reads.
fn child_ini(reply: &Value) -> &Value {
    &reply["ini"]
}

/// A host configuration that sets every inherited kind of thing: entries, a virtual
/// prepend, and the identity strings.
fn host_config() -> SapiConfig {
    // PHP defines PHP_BINARY only for a path it can resolve and execute, so the host's
    // is this test binary, canonicalized the way PHP does.
    let executable = fs::canonicalize(env::current_exe().expect("current_exe"))
        .expect("canonical executable")
        .to_string_lossy()
        .into_owned();

    cli_config()
        .ini_entry("allow_url_include", "1")
        .ini_entry("auto_prepend_file", VIRTUAL_PREPEND)
        .ini_entry("memory_limit", "192M")
        .ini_entry("display_errors", "stderr")
        .executable_location(executable)
        .pretty_name("Floor Host")
        .server_software("floor-host/1")
}

/// The child sees the host's INI, not the engine defaults: the same
/// `auto_prepend_file` (a virtual name the child must not open as a file, and which
/// it runs once, before its autoload file), `memory_limit` and `display_errors` as
/// the parent, and the same `PHP_BINARY`, Server API name and `SERVER_SOFTWARE`. It
/// stays the `cli` SAPI.
fn child_inherits_the_host_ini(process: EngineProcess) -> CaseResult {
    start_with_children_and(&process, FingerprintSecret::ephemeral()?, host_config())?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;
    let child = child_ini(reply);

    for (name, expected) in [
        ("auto_prepend_file", VIRTUAL_PREPEND),
        ("memory_limit", "192M"),
        ("display_errors", "stderr"),
        ("sapi", "cli"),
        ("server_api", "Floor Host"),
    ] {
        ensure(child[name] == expected, || {
            format!(
                "child {name} is {}, expected {expected}: {reply}",
                child[name]
            )
        })?;
    }

    ensure(
        child["php_binary"] != "" && child["php_binary"] == round_trip["parent_ini"]["php_binary"],
        || format!("PHP_BINARY differs or is empty in the child: {round_trip}"),
    )?;
    ensure(reply["prepended"] == "virtual", || {
        format!("the child did not run the host's auto_prepend_file: {reply}")
    })?;
    ensure(reply["autoload_saw_prepend"] == true, || {
        format!("the autoload file loaded before the prepend ran: {reply}")
    })?;
    ensure(child == &round_trip["parent_ini"], || {
        format!(
            "child ini {child} differs from parent {}",
            round_trip["parent_ini"]
        )
    })
}

/// A child that starts a child passes the same INI on: its own record comes from its
/// preamble, so a grandchild is not left with the defaults.
fn grandchild_inherits_the_same_ini(process: EngineProcess) -> CaseResult {
    start_with_children_and(&process, FingerprintSecret::ephemeral()?, host_config())?;

    let round_trip = child_round_trip_with("", true, "")?;
    let reply = child_reply(&round_trip)?;
    let grandchild = &reply["grandchild"];

    ensure(grandchild["exit"] == 0, || {
        format!("the grandchild did not finish cleanly: {reply}")
    })?;

    let grand = &grandchild["reply"];

    ensure(child_ini(grand) == &round_trip["parent_ini"], || {
        format!(
            "grandchild ini {} differs from the host's {}",
            child_ini(grand),
            round_trip["parent_ini"]
        )
    })?;
    ensure(grand["prepended"] == "virtual", || {
        format!("the grandchild did not run the prepend: {grand}")
    })
}

/// An `auto_prepend_file` that comes from a `php.ini` the child loads (through the
/// inherited `ini_path`) is run too, because the child asks the engine for the
/// value rather than re-reading the host's entries.
fn child_runs_a_prepend_that_php_ini_set(process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;

    fs::write(
        directory.path().join("php.ini"),
        format!("allow_url_include=1\nauto_prepend_file=\"{VIRTUAL_PREPEND}\"\n"),
    )?;

    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        cli_config()
            .ignore_php_ini(false)
            .ini_path(directory.path().to_string_lossy().into_owned()),
    )?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(
        child_ini(reply)["auto_prepend_file"] == VIRTUAL_PREPEND,
        || format!("the child did not load the host's php.ini: {reply}"),
    )?;
    ensure(reply["prepended"] == "virtual", || {
        format!("a prepend from php.ini did not run in the child: {reply}")
    })
}

/// A host that lets PHP read a `php.ini` from the working directory has its child do
/// the same.
fn child_loads_the_working_directory_php_ini_when_the_host_does(
    process: EngineProcess,
) -> CaseResult {
    let directory = tempfile::tempdir()?;

    fs::write(directory.path().join("php.ini"), "memory_limit=77M\n")?;
    env::set_current_dir(directory.path())?;

    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        cli_config().ignore_php_ini(false).ignore_cwd_ini(false),
    )?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(round_trip["parent_ini"]["memory_limit"] == "77M", || {
        format!("the host did not load the working-directory php.ini: {round_trip}")
    })?;
    ensure(child_ini(reply)["memory_limit"] == "77M", || {
        format!("the child did not load the working-directory php.ini: {reply}")
    })
}

/// The boot snippet leaves no variable in the global scope: a prepend sees no `$p`
/// before it runs and keeps the `$p` it defines.
fn prepend_keeps_its_own_global_p(process: EngineProcess) -> CaseResult {
    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        cli_config()
            .ini_entry("allow_url_include", "1")
            .ini_entry("auto_prepend_file", GLOBAL_P_PREPEND),
    )?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(reply["prepend_saw_p"] == "clean", || {
        format!("the boot snippet leaked a global into the prepend: {reply}")
    })?;
    ensure(reply["prepend_global_p"] == "mine", || {
        format!("the prepend's own global $p did not survive the boot: {reply}")
    })
}

/// A value a script changed with `ini_set` is request state: the child starts with
/// the host's startup value.
fn child_does_not_inherit_ini_set(process: EngineProcess) -> CaseResult {
    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        cli_config().ini_entry("memory_limit", "192M"),
    )?;

    let round_trip = child_round_trip_with("", false, "ini_set('memory_limit', '77M');")?;
    let reply = child_reply(&round_trip)?;

    ensure(round_trip["parent_ini"]["memory_limit"] == "77M", || {
        format!("the parent's ini_set did not apply: {round_trip}")
    })?;
    ensure(child_ini(reply)["memory_limit"] == "192M", || {
        format!("the child inherited a run-time ini_set: {reply}")
    })
}

/// A prepend PHP cannot open is fatal in the child, as it is for a primary script:
/// the child exits 255 before the child entry runs, so no reply frame is sent.
fn child_with_a_missing_prepend_exits_fatal(process: EngineProcess) -> CaseResult {
    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        cli_config().ini_entry("auto_prepend_file", "/nonexistent/ripht-prepend.php"),
    )?;

    let round_trip = child_round_trip("")?;

    ensure(round_trip["child_exit"] == 255, || {
        format!("expected the child to exit 255: {round_trip}")
    })?;
    ensure(round_trip["reply"].is_null(), || {
        format!("a child that failed its prepend sent a reply: {round_trip}")
    })
}

/// A child that cannot call its entry ends with the boot-refused status before the
/// bootstrap or the entry runs, and its stderr names the entry, the autoload file
/// and what is missing.
fn a_child_without_its_entry_says_what_is_missing(_process: EngineProcess) -> CaseResult {
    const NO_METHOD: &str =
        "class TestChild\\Entry has no public static method main (autoload file: FILE)";

    for (autoload, missing) in [
        ("missing.php", "autoload file FILE does not exist"),
        (
            "no_class.php",
            "class TestChild\\Entry not found (autoload file: FILE)",
        ),
        ("no_method.php", NO_METHOD),
        ("interface.php", NO_METHOD),
        ("trait.php", NO_METHOD),
    ] {
        let autoload = boot_error_fixture(autoload);
        let (status, stdout, stderr) = spawn_crafted_child(&crafted_preamble(&autoload, &[])?)?;
        let stderr = String::from_utf8_lossy(&stderr);
        let line = format!(
            "ripht: cannot run the PHP child entry TestChild\\Entry::main: {}",
            missing.replace("FILE", &autoload.display().to_string())
        );

        ensure(status == Some(98), || {
            format!("expected exit 98, got {status:?}; stderr {stderr}")
        })?;
        ensure(stdout.is_empty(), || {
            format!("stdout was {:?}", String::from_utf8_lossy(&stdout))
        })?;
        ensure(stderr.trim_end() == line, || {
            format!("expected {line:?}, got {stderr:?}")
        })?;
    }

    Ok(())
}

/// What the entry returns goes to PHP's `exit()`, and an entry that returns nothing
/// ends with 0.
fn a_child_exits_with_what_its_entry_returns(_process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let autoload = directory.path().join("autoload.php");
    let expected = [
        ("", 0, ""),
        ("return null;", 0, ""),
        ("return 7;", 7, ""),
        ("return true;", 1, ""),
        ("return false;", 0, ""),
        ("return 2.0;", 2, ""),
        ("return 2.5;", 2, "loses precision"),
        ("return 'done';", 0, "done"),
        ("return [];", 255, "Uncaught TypeError"),
    ];

    for (returned, status, output) in expected {
        fs::write(
            &autoload,
            format!(
                "<?php namespace TestChild; final class Entry {{ public static function main() {{ {returned} }} }}"
            ),
        )?;
        let (ended, stdout, stderr) = spawn_crafted_child(&crafted_preamble(&autoload, &[])?)?;
        let written = String::from_utf8([stdout, stderr].concat())?;

        ensure(
            ended == Some(status)
                && written.contains(output)
                && written.is_empty() == output.is_empty(),
            || format!("an entry with `{returned}` exited {ended:?} and wrote {written:?}"),
        )?;
    }

    Ok(())
}

/// A process that an `opcache.preload` script leaves running does not hold the child's
/// socket, so the parent reads end-of-file once the child has ended.
#[cfg(unix)]
fn a_process_a_preload_script_starts_holds_no_socket(_process: EngineProcess) -> CaseResult {
    let directory = tempfile::tempdir()?;
    let script = directory.path().join("preload.php");
    let pid_file = directory.path().join("pid");
    fs::write(
        &script,
        "<?php file_put_contents(__DIR__ . '/pid', exec('sleep 60 > /dev/null 2>&1 & echo $!'));",
    )?;
    let preamble = crafted_preamble(
        &boot_error_fixture("stand_in.php"),
        &[
            ("opcache.enable", "1"),
            ("opcache.enable_cli", "1"),
            ("opcache.preload", &script.to_string_lossy()),
            // Opcache refuses to preload as root without it.
            ("opcache.preload_user", "root"),
        ],
    )?;
    let (child, mut parent) = start_crafted_child(&preamble, Stdio::piped())?;
    // macOS refuses the option once the child has closed its end.
    parent.set_read_timeout(Some(CASE_BOUND / 3))?;
    let (status, _, stderr) = wait_bounded(child, CASE_BOUND)?;
    let left_running: libc::pid_t = fs::read_to_string(&pid_file)
        .map_err(|error| {
            format!(
                "the preload script did not run ({error}); stderr {}",
                String::from_utf8_lossy(&stderr)
            )
        })?
        .parse()?;

    let read = parent.read(&mut [0]);
    // SAFETY: `left_running` is the `sleep` this case's own preload script started.
    unsafe { libc::kill(left_running, libc::SIGKILL) };

    ensure(status == Some(93), || {
        format!("expected child entry's 93, got {status:?}")
    })?;
    ensure(matches!(read, Ok(0)), || {
        format!("the parent read no end-of-file: {read:?}")
    })
}

/// A child shares its parent's stdout, which a stream handle can have made
/// non-blocking. The child then waits for a slow reader and loses no output.
#[cfg(unix)]
fn a_child_loses_no_output_to_a_slow_reader(_process: EngineProcess) -> CaseResult {
    const LENGTH: usize = 1_000_000;

    let directory = tempfile::tempdir()?;
    let autoload = directory.path().join("autoload.php");
    fs::write(
        &autoload,
        format!(
            "<?php namespace TestChild; final class Entry {{ public static function main(): int {{ echo str_repeat(\"line\\n\", {}); return 0; }} }}",
            LENGTH / 5
        ),
    )?;
    let (mut reader, writer) = std::io::pipe()?;
    // SAFETY: F_SETFL only sets the status flags of a pipe this case owns.
    if unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let filled = writer.try_clone()?;
    let (child, parent) = start_crafted_child(&crafted_preamble(&autoload, &[])?, writer.into())?;
    wait_until_full(&filled)?;
    drop(filled);
    let mut output = Vec::new();
    reader.read_to_end(&mut output)?;
    drop(parent);
    let (status, _, stderr) = wait_bounded(child, CASE_BOUND)?;

    ensure(output.len() == LENGTH && status == Some(0), || {
        format!(
            "{} of {LENGTH} bytes arrived; exit {status:?}; stderr {}",
            output.len(),
            String::from_utf8_lossy(&stderr)
        )
    })
}

/// Waits until a write to `pipe` would block.
#[cfg(unix)]
fn wait_until_full(pipe: &std::io::PipeWriter) -> CaseResult {
    let end = Instant::now() + CASE_BOUND;
    let mut writable = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `writable` is one valid entry for the whole call.
    while unsafe { libc::poll(&raw mut writable, 1, 0) } != 0 {
        ensure(Instant::now() < end, || {
            "the child never filled its stdout".to_owned()
        })?;
        std::thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

/// The autoload's return value is not part of the boot contract: one that declares
/// the entry and returns `false` still reaches the child entry.
fn an_autoload_returning_false_still_boots(_process: EngineProcess) -> CaseResult {
    let autoload = boot_error_fixture("returns_false.php");
    let (status, _stdout, stderr) = spawn_crafted_child(&crafted_preamble(&autoload, &[])?)?;

    ensure(status == Some(93), || {
        format!(
            "expected child entry's 93, got {status:?}; stderr {}",
            String::from_utf8_lossy(&stderr)
        )
    })
}

/// An autoload the prepend already included still reaches the child entry.
fn an_autoload_the_prepend_included_still_boots(_process: EngineProcess) -> CaseResult {
    let autoload = boot_error_fixture("stand_in.php");
    let prepend = autoload.to_string_lossy().into_owned();
    let preamble = crafted_preamble(&autoload, &[("auto_prepend_file", &prepend)])?;
    let (status, _stdout, stderr) = spawn_crafted_child(&preamble)?;

    ensure(status == Some(93), || {
        format!(
            "expected child entry's 93, got {status:?}; stderr {}",
            String::from_utf8_lossy(&stderr)
        )
    })
}

/// A parse error in the autoload stays PHP's fatal error, not the boot diagnostic.
fn a_broken_autoload_stays_fatal(_process: EngineProcess) -> CaseResult {
    let autoload = boot_error_fixture("broken.php");
    let (status, stdout, stderr) = spawn_crafted_child(&crafted_preamble(&autoload, &[])?)?;
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );

    ensure(status == Some(255), || {
        format!("expected exit 255, got {status:?}; output {output}")
    })?;
    ensure(output.contains("syntax error"), || {
        format!("no parse error reported: {output}")
    })?;
    ensure(!output.contains("PHP child entry"), || {
        format!("a parse error was reported as a missing entry: {output}")
    })
}

/// Through `ripht_process_run`, a child whose autoload lacks the entry exits with the
/// boot-refused status and sends no reply.
fn a_child_without_its_entry_sends_no_reply(process: EngineProcess) -> CaseResult {
    process.child_boot(ChildBoot::new(
        boot_error_fixture("no_class.php"),
        "TestChild\\Entry::main",
    ))?;
    process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;
    process.start(cli_config())?;

    let round_trip = child_round_trip("")?;

    ensure(round_trip["child_exit"] == 98, || {
        format!("expected the child to exit 98: {round_trip}")
    })?;
    ensure(round_trip["reply"].is_null(), || {
        format!("a child without its entry sent a reply: {round_trip}")
    })
}

/// A host that set no INI of its own: the child gets the Ripht defaults, and no time
/// limit.
fn child_of_a_host_with_no_ini_gets_the_defaults(process: EngineProcess) -> CaseResult {
    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        SapiConfig::new().sapi_name("cli"),
    )?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;
    let child = child_ini(reply);

    for (name, expected) in [
        ("display_errors", "1"),
        ("html_errors", "0"),
        ("max_execution_time_startup", "0"),
        ("auto_prepend_file", ""),
    ] {
        ensure(child[name] == expected, || {
            format!(
                "child {name} is {}, expected {expected}: {reply}",
                child[name]
            )
        })?;
    }

    ensure(reply["prepended"].is_null(), || {
        format!("a child with no host prepend ran one: {reply}")
    })
}

/// An explicit host `max_execution_time` stands in the child.
fn child_keeps_a_host_time_limit(process: EngineProcess) -> CaseResult {
    start_with_children_and(
        &process,
        FingerprintSecret::ephemeral()?,
        SapiConfig::new()
            .sapi_name("cli")
            .ini_entry("max_execution_time", "7"),
    )?;

    let round_trip = child_round_trip("")?;
    let reply = child_reply(&round_trip)?;

    ensure(
        child_ini(reply)["max_execution_time_startup"] == "7",
        || format!("the host's time limit did not reach the child: {reply}"),
    )
}

/// A preamble whose INI PHP cannot hold (an embedded NUL, a newline, a bad key) ends
/// the child with 98 before it runs PHP, naming the engine.
fn child_refuses_ini_php_cannot_hold(_process: EngineProcess) -> CaseResult {
    for (label, key, value) in [
        ("nul in a value", "k", "a\0b"),
        ("newline in a value", "k", "a\nb"),
        ("nul in a key", "bad\0key", "1"),
        ("bad key", "bad=key", "1"),
    ] {
        let frame = crafted_preamble(&fixture_autoload(), &[(key, value)])?;
        let (status, stdout, stderr) = spawn_crafted_child(&frame)?;
        let stderr = String::from_utf8_lossy(&stderr);

        ensure(status == Some(98), || {
            format!("{label}: expected exit 98, got {status:?}; stderr {stderr}")
        })?;
        ensure(stdout.is_empty(), || format!("{label}: wrote to stdout"))?;
        ensure(stderr.contains("engine"), || {
            format!("{label}: stderr does not name the engine: {stderr}")
        })?;
    }

    Ok(())
}

/// INI too large for the preamble is an error at `start`, not a refusal at the first
/// crossing, when a child boot is set.
fn oversized_ini_refuses_at_start(process: EngineProcess) -> CaseResult {
    process.child_boot(ChildBoot::new(fixture_autoload(), "TestChild\\Entry::main"))?;

    let error = process
        .start(cli_config().ini_entry("auto_prepend_file", "x".repeat(4096)))
        .expect_err("an oversized INI must not start an engine with a child boot");

    ensure(error.to_string().contains("child_ini_too_large"), || {
        format!("expected child_ini_too_large, got {error}")
    })
}

struct Untouched;

impl CompileTransform for Untouched {
    fn name(&self) -> &str {
        "untouched"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, _path: &Path, _source: &[u8]) -> Compiled {
        Compiled::Unchanged
    }
}

/// `EngineProcess::enter` boots a child before the host can hand it a config, so its
/// files would compile without the host's transforms.
fn compile_transforms_refuse_at_start(process: EngineProcess) -> CaseResult {
    process.child_boot(ChildBoot::new(fixture_autoload(), "TestChild\\Entry::main"))?;

    let error = process
        .start(cli_config().compile_transform(Untouched))
        .expect_err("an engine must not start with transforms its children lack");

    ensure(
        matches!(error, EngineProcessError::ChildCompileTransforms),
        || format!("expected ChildCompileTransforms, got {error}"),
    )
}

/// The same check when the child boot is set after the engine has started.
fn compile_transforms_refuse_a_later_child_boot(process: EngineProcess) -> CaseResult {
    process.start(cli_config().compile_transform(Untouched))?;

    let error = process
        .child_boot(ChildBoot::new(fixture_autoload(), "TestChild\\Entry::main"))
        .expect_err("an engine with transforms must refuse the child boot");

    ensure(
        matches!(error, EngineProcessError::ChildCompileTransforms),
        || format!("expected ChildCompileTransforms, got {error}"),
    )
}

/// The same check when the child boot is set after the engine has started.
fn oversized_ini_refuses_a_later_child_boot(process: EngineProcess) -> CaseResult {
    process.start(cli_config().ini_entry("auto_prepend_file", "x".repeat(4096)))?;

    let error = process
        .child_boot(ChildBoot::new(fixture_autoload(), "TestChild\\Entry::main"))
        .expect_err("an oversized INI must refuse the child boot");

    ensure(error.to_string().contains("child_ini_too_large"), || {
        format!("expected child_ini_too_large, got {error}")
    })
}

/// Declares `start()`, which starts a child on one of the tasks of
/// `TestChild\Tasks`, and `reply()`, which reads a child's reply to its end.
const TASKS_PHP: &str = r#"
    function start(string $task): array {
        $run = ripht_process_run();
        if (isset($run['handle'])) {
            ripht_fd_write($run['handle'], $task);
        }
        return $run;
    }
    function reply(array $run): string {
        $reply = '';
        while (($data = ripht_fd_read($run['handle'], 65536)['data'] ?? '') !== '') {
            $reply .= $data;
        }
        return $reply;
    }
"#;

/// The boot for children that run `TestChild\Tasks::main`.
fn tasks_boot() -> ChildBoot {
    let autoload =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/child_tasks/autoload.php");

    ChildBoot::new(autoload, "TestChild\\Tasks::main")
}

/// At the limit, a running child refuses the next one, and a child that ended
/// makes room even though PHP never reaps it.
fn a_child_that_ended_frees_its_place_before_it_is_reaped(process: EngineProcess) -> CaseResult {
    process.child_boot(tasks_boot().max_active(1))?;
    process.start(cli_config())?;

    let value = run_json(&format!(
        r#"{TASKS_PHP}
        $first = start('wait');
        $refused = start('wait');
        ripht_fd_close($first['handle']);
        $giveUp = microtime(true) + 10;
        do {{
            usleep(10_000);
            $second = start('wait');
        }} while (!isset($second['handle']) && microtime(true) < $giveUp);
        echo json_encode(['refused' => $refused['reason'] ?? null, 'second' => $second['ok'] ?? $second]);
        "#
    ))?;

    ensure(
        value == serde_json::json!({"refused": "child_capacity", "second": true}),
        || format!("unexpected responses: {value}"),
    )
}

fn a_nested_child_has_its_parents_limit(process: EngineProcess) -> CaseResult {
    process.child_boot(tasks_boot().max_active(2))?;
    process.start(cli_config())?;

    let started = run_json(&format!("{TASKS_PHP} echo reply(start('nested count'));"))?;

    ensure(started == 2, || {
        format!("a child limited to 2 started {started} children")
    })
}

/// A process without a limit runs more children than the default of 8, and so do
/// its children.
fn any_number_of_children_run_without_a_limit(process: EngineProcess) -> CaseResult {
    process.child_boot(tasks_boot().unlimited())?;
    process.start(cli_config())?;

    let started = run_json(&format!(
        r#"{TASKS_PHP}
        $running = [];
        while (count($running) < 9 && isset(($run = start('wait'))['handle'])) {{
            $running[] = $run;
        }}
        echo json_encode([count($running), (int) reply(start('nested count'))]);
        "#
    ))?;

    ensure(started == serde_json::json!([9, 9]), || {
        format!("started {started} children")
    })
}

/// A script's `chdir()` moves neither its own children nor the children of those.
fn children_start_in_the_directory_php_started_in(process: EngineProcess) -> CaseResult {
    process.child_boot(tasks_boot())?;
    process.start(cli_config())?;

    let started_in = env::current_dir()?.canonicalize()?;
    let value = run_json(&format!(
        r#"{TASKS_PHP}
        chdir(sys_get_temp_dir());
        echo json_encode([
            'child' => realpath(reply(start('directory'))),
            'nested' => realpath(reply(start('nested directory'))),
        ]);
        "#
    ))?;

    for child in ["child", "nested"] {
        let directory = value[child].as_str().unwrap_or_default();

        ensure(Path::new(directory).canonicalize()? == started_in, || {
            format!(
                "{child} started in {directory}, not {}",
                started_in.display()
            )
        })?;
    }

    Ok(())
}

/// A poll without a timeout returns once `max_execution_time` ran out, and so does a
/// read on a blocking handle on macOS. PHP then raises its own error where its timer
/// counts the wait, instead of being ended by its hard timeout.
fn a_wait_ends_at_the_execution_time_limit(process: EngineProcess) -> CaseResult {
    process.start(cli_config().ini_entry("html_errors", "0"))?;

    ensure_the_limit_ends(
        "ripht_fd_arm($handle, true, false); set_time_limit(1); ripht_fd_poll(null);",
    )?;
    #[cfg(target_os = "macos")]
    ensure_the_limit_ends("set_time_limit(1); ripht_fd_read($handle, 1);")?;

    Ok(())
}

fn ensure_the_limit_ends(wait: &str) -> CaseResult {
    let counts_waits = cfg!(any(
        windows,
        all(target_os = "macos", target_arch = "aarch64")
    ));
    // PHP's timer can fire late on a busy machine. A wait that returned at once
    // still goes on before the timer fires.
    let late = if counts_waits {
        "$until = hrtime(true) + 500_000_000; while (hrtime(true) < $until);"
    } else {
        ""
    };
    let started = Instant::now();
    let result = Engine::execute_cli(CliRequest::new().build_inline(format!(
        "ripht_fd_open(); $handle = ripht_fd_socketpair()['read']; {wait} {late} echo 'went on';"
    )))?;
    let output = result.text();

    ensure(started.elapsed() < CASE_BOUND / 2, || {
        format!("{wait} returned after {:?}", started.elapsed())
    })?;
    ensure(output.contains("went on") != counts_waits, || {
        format!("{wait} wrote {output:?}")
    })?;
    ensure(
        output.contains("Maximum execution time of 1 second exceeded") == counts_waits,
        || format!("{wait} wrote {output:?}"),
    )
}

/// A poll without a timeout returns at the deadline the host set for the request.
fn a_poll_ends_at_the_hosts_deadline(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let directory = tempfile::tempdir()?;
    let script = directory.path().join("poll.php");
    fs::write(&script, "<?php ripht_fd_open(); ripht_fd_poll(null);")?;
    let started = Instant::now();
    let control = Arc::new(ExecutionControl::with_deadline(
        started + Duration::from_millis(300),
    ));

    Engine::execute_with_sink_and_options(
        WebRequest::get().build(&script)?,
        BufferedResponseSink::with_capacity(64),
        ExecutionOptions::default()
            .request_state(Arc::new(Arc::downgrade(&control)))
            .control(control),
    )?;

    ensure(started.elapsed() < CASE_BOUND / 2, || {
        format!("the poll returned after {:?}", started.elapsed())
    })
}

/// Declares `fork()`, which runs `$copy` and `exit()` in a copy of this process and
/// waits for the copy to end.
///
/// The copy returns from the engine as its parent does, finds no JSON, and ends with
/// the case.
#[cfg(unix)]
const FORK_PHP: &str = r#"
    function fork(callable $copy): void {
        if (($pid = pcntl_fork()) === 0) {
            $copy();
            exit(0);
        }
        pcntl_waitpid($pid, $status);
    }
"#;

#[cfg(unix)]
fn a_forked_copy_leaves_the_children_of_its_parent_running(process: EngineProcess) -> CaseResult {
    process.child_boot(tasks_boot())?;
    process.start(cli_config())?;

    let value = run_json(&format!(
        r#"{TASKS_PHP} {FORK_PHP}
        $ends = [
            'exits' => fn (array $run) => null,
            'kills' => fn (array $run) => ripht_process_kill($run['pid']),
            'starts its own' => fn (array $run) => reply(start('directory')),
        ];
        echo json_encode(array_map(function (callable $end) {{
            $run = ripht_process_run();
            fork(fn () => $end($run));
            ripht_fd_write($run['handle'], 'directory');
            return [reply($run) === getcwd(), ripht_process_reap($run['pid'])['exit'] ?? null];
        }}, $ends));
        "#
    ))?;

    ensure(
        value
            == serde_json::json!({
                "exits": [true, 0],
                "kills": [true, 0],
                "starts its own": [true, 0],
            }),
        || format!("the children responded and ended with {value}"),
    )
}

#[cfg(unix)]
fn a_forked_copy_leaves_the_waits_of_its_parent_alone(process: EngineProcess) -> CaseResult {
    process.start(cli_config())?;

    let value = run_json(&format!(
        r#"{FORK_PHP}
        ripht_fd_open();
        ['read' => $read, 'write' => $write] = ripht_fd_socketpair();
        ripht_fd_arm($read, true, false);
        $ends = [
            'exits' => fn () => null,
            'closes' => fn () => ripht_fd_close($read),
            'waits' => fn () => ripht_fd_poll(10_000_000),
        ];
        echo json_encode(array_map(function (callable $end) use ($read, $write) {{
            fork($end);
            $started = hrtime(true);
            $early = ripht_fd_poll(200_000_000)['events'];
            $waited = hrtime(true) - $started >= 200_000_000;
            ripht_fd_write($write, 'x');
            $ready = array_column(ripht_fd_poll(5_000_000_000)['events'], 'handle');
            ripht_fd_read($read, 1);
            return [$early, $waited, $ready === [$read]];
        }}, $ends));
        "#
    ))?;

    let undisturbed = serde_json::json!([[], true, true]);
    ensure(
        value
            == serde_json::json!({
                "exits": undisturbed,
                "closes": undisturbed,
                "waits": undisturbed,
            }),
        || format!("the waits returned {value}"),
    )
}

/// Set for the copy of this binary that
/// [`a_child_runs_the_program_of_its_parent_after_an_update`] replaces.
const COPY_ENV: &str = "RIPHT_TEST_FLOOR_COPY";

/// An update gives another program the name of the running one's file. macOS starts a
/// program only by its name, and there the child is refused.
fn a_child_runs_the_program_of_its_parent_after_an_update(process: EngineProcess) -> CaseResult {
    if env::var_os(COPY_ENV).is_none() {
        let directory = tempfile::tempdir()?;
        let copy = directory
            .path()
            .join(format!("program{}", env::consts::EXE_SUFFIX));
        // macOS takes seconds to check a new file before it runs it, and Windows
        // deletes no name of a file that still runs.
        if cfg!(windows) || fs::hard_link(env::current_exe()?, &copy).is_err() {
            fs::copy(env::current_exe()?, &copy)?;
        }
        let copy = Command::new(copy)
            .env(COPY_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (status, _, stderr) = wait_bounded(copy, CASE_BOUND / 2)?;

        return ensure(status == Some(0), || {
            format!("exit {status:?}: {}", String::from_utf8_lossy(&stderr))
        });
    }

    start_with_children(&process, FingerprintSecret::ephemeral()?)?;
    let program = env::current_exe()?;
    let other = program.with_extension("new");
    #[cfg(unix)]
    {
        fs::write(&other, "#!/bin/sh\nexit 3\n")?;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let system = PathBuf::from(env::var_os("SystemRoot").ok_or("no SystemRoot")?);
        fs::copy(system.join("System32").join("whoami.exe"), &other)?;
        fs::rename(&program, program.with_extension("old"))?;
    }
    fs::rename(&other, &program)?;

    let round_trip = child_round_trip("")?;

    if cfg!(target_os = "macos") {
        let refused = format!(
            "program executable {} was replaced; restart the program",
            program.display()
        );

        return ensure(round_trip["run"]["reason"] == refused, || {
            format!("the child was not refused: {round_trip}")
        });
    }

    child_reply(&round_trip).map(|_| ())
}
