//! The fixtures shared by the `ripht-cli` command tests: PHP builds, the
//! external tools some tests run, and waits with a limit.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ripht::advanced::build::{BuildStore, BuildStoreError, PhpRelease, REQUIRED_PHP_HEADERS};
use ripht::execution::PHP_VERSION;
use ripht::runtime::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests,
    RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfile,
    RuntimeProfileInput, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use ripht::{PhpBuild, PhpBuildError};
use ripht_build::{
    BuildActivationMode, BuildId, BuildSapi, PackageSourcePolicy, ResolvedArtifact,
    ResolvedArtifactKind, RuntimeBuildLock, RuntimeRecipe,
};
use sha2::{Digest, Sha256};

/// A generation's worker executable.
#[cfg(unix)]
pub const WORKER: &str = "worker";
/// A generation's PHP executable.
#[cfg(unix)]
pub const PHP: &str = "php";
/// A generation's worker executable.
#[cfg(windows)]
pub const WORKER: &str = "worker.exe";
/// A Windows generation's PHP binary is its worker.
#[cfg(windows)]
pub const PHP: &str = WORKER;

/// A temporary directory removed on drop, even after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` cannot delete it and hides
/// that failure. Drop restores owner access to every directory, removes the tree,
/// and panics with the path when that fails, or reports it on stderr when the
/// thread is already panicking.
pub struct TempDirectory(PathBuf);

impl TempDirectory {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirectory {
    #[allow(
        clippy::disallowed_macros,
        reason = "Test fixture reports cleanup failures"
    )]
    fn drop(&mut self) {
        let Err(error) = make_tree_writable(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
        else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if thread::panicking() {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

pub fn tempdir() -> io::Result<TempDirectory> {
    tempfile::tempdir().map(|directory| TempDirectory(directory.keep()))
}

/// `ripht` run from `directory`, with a home of its own inside it.
pub fn ripht_command(directory: &Path) -> Command {
    let mut command = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &directory.join(".ripht-test-home"),
    );
    command.current_dir(directory);
    command
}

/// [`ripht_command`] for a command that starts the CLI test worker
/// [`write_bundle`] installs, which responds only to an executed worker's
/// handshake.
pub fn test_worker_command(directory: &Path) -> Command {
    let mut command = ripht_command(directory);
    command.env("RIPHT_TEST_EXEC_WORKERS", "1");
    command
}

/// `program` with `home`, an absolute path, as its Ripht home and build store root, so no
/// machine-wide `ripht use` selection, store, build choice or lease reaches it.
pub fn isolated_command(program: impl AsRef<OsStr>, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("HOME", home)
        .env("RIPHT_HOME", home)
        .env_remove("RIPHT_PHP_BUILD")
        .env_remove("RIPHT_BUILD_STORE")
        .env_remove("RIPHT_LEASE_FD")
        .env_remove("RIPHT_TEST_EXEC_WORKERS");
    command
}

/// `child`'s exit status.
///
/// # Panics
///
/// When `child` still runs after `limit`. It is killed first.
pub fn exit_within(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("the process is waitable") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process {} did not end within {limit:?}", child.id());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `command` and returns its exit status and output.
///
/// # Panics
///
/// As [`exit_within`].
pub fn output_within(command: &mut Command, limit: Duration) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    finish_within(child, limit)
}

/// `child`'s exit status and what it wrote to its piped output streams.
///
/// # Panics
///
/// As [`exit_within`].
pub fn finish_within(mut child: Child, limit: Duration) -> Output {
    let stdout = child.stdout.take().map(read_to_end);
    let stderr = child.stderr.take().map(read_to_end);
    let status = exit_within(&mut child, limit);
    let written = |stream: Option<JoinHandle<Vec<u8>>>| {
        stream.map_or_else(Vec::new, |stream| stream.join().expect("stream reader"))
    };

    Output {
        status,
        stdout: written(stdout),
        stderr: written(stderr),
    }
}

/// What a command says when it waits for another one.
pub const WAITING: &str =
    "Waiting for another Ripht command to finish changing your PHP builds...\n";

/// Holds the lock of the build store at `store`, as a command that changes its
/// builds does.
pub fn change_builds(store: &Path) -> File {
    let lock = File::open(store.join(".publication.lock")).expect("open the store's lock");
    lock.lock().expect("lock the store");
    lock
}

/// `command`'s exit status and stderr, with the build store at `store` locked
/// until it says that it waits.
///
/// # Panics
///
/// When it does not say so within 30 seconds, or still runs a minute later.
pub fn finish_after_waiting(command: &mut Command, store: &Path) -> (ExitStatus, String) {
    let lock = change_builds(store);
    let stderr = tempfile::NamedTempFile::new().expect("create the stderr file");
    let written = || fs::read_to_string(stderr.path()).expect("read stderr");
    let mut child = command
        .stdout(Stdio::null())
        .stderr(stderr.reopen().expect("reopen the stderr file"))
        .spawn()
        .expect("the command starts");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !written().contains(WAITING) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let said = written().contains(WAITING);
    lock.unlock().expect("unlock the store");
    let status = exit_within(&mut child, Duration::from_secs(60));

    assert!(said, "{command:?} did not say that it waits: {}", written());
    (status, written())
}

/// The one JSON document a successful command printed.
pub fn json_output(output: &Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}; {stderr}", output.status);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}): {}; {stderr}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// `source`'s lines, read on their own thread, so its writer never waits on a full
/// pipe.
pub fn lines(source: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(source).lines().map_while(Result::ok) {
            // Nobody may be reading any more, and the writer still needs a reader.
            let _ = sender.send(line);
        }
    });
    lines
}

/// The address `ripht serve` listens on, read from its JSON `log`.
///
/// # Panics
///
/// When it does not listen within 60 seconds, its workers started included.
pub fn listening_address(log: &Receiver<String>) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = log.recv_timeout(remaining) else {
            panic!("ripht serve does not listen: {}", seen.join("\n"));
        };
        let event = serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default();
        seen.push(line);
        if event["event"] == "server.ready"
            && let Some(address) = event["address"].as_str()
        {
            return address.to_owned();
        }
    }
}

/// Reads `source` on its own thread, so its writer never waits on a full pipe.
pub fn read_to_end(mut source: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).expect("read the stream");
        bytes
    })
}

/// php's own command: `RIPHT_STOCK_PHP`, else the one in the PHP prefix this
/// build links.
#[cfg(unix)]
pub fn stock_php() -> PathBuf {
    std::env::var_os("RIPHT_STOCK_PHP")
        .map(PathBuf::from)
        .unwrap_or_else(|| build_prefix().join("bin/php"))
}

/// The usage text in php's `stdout` as Ripht prints it: Ripht refuses `--repeat`.
#[cfg(unix)]
pub fn without_repeat(stdout: Vec<u8>) -> String {
    String::from_utf8(stdout).expect("UTF-8 usage").replace(
        "  --repeat <count> Repeat script execution <count> times.\n                   For internal purposes only.\n\n",
        "",
    )
}

/// The PHP prefix this build links, selected as the build selects it.
pub fn build_prefix() -> PathBuf {
    let home = std::env::home_dir();
    let version = std::env::var_os(ripht_runtime_manifest::PHP_VERSION_ENV)
        .map(|value| value.to_string_lossy().into_owned());
    let explicit = std::env::var_os(ripht_runtime_manifest::PHP_PREFIX_ENV).map(PathBuf::from);
    let candidates = ripht_runtime_manifest::prefix_candidates(
        home.as_deref().and_then(Path::to_str),
        version.as_deref(),
        explicit.as_deref(),
    )
    .expect("prefix candidates");
    ripht_runtime_manifest::select_php_prefix(
        std::env::consts::OS,
        std::env::consts::ARCH,
        target_env(),
        &candidates,
        ripht_runtime_manifest::query_libs,
    )
    .expect("the prefix the build links")
    .path()
    .to_path_buf()
}

/// Compiles `fixtures/extensions/<name>.c` against the headers of the PHP this
/// build links, and returns the shared object it puts in `directory`.
#[cfg(unix)]
pub fn compile_extension(name: &str, directory: &Path) -> PathBuf {
    let include = build_prefix().join("include/php");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/extensions")
        .join(name)
        .with_extension("c");
    let object = directory.join(name).with_extension("so");
    let mut compiler = Command::new(std::env::var_os("CC").unwrap_or_else(|| "cc".into()));
    compiler.args(["-O1", "-fPIC"]);
    for subdirectory in ["", "main", "Zend", "TSRM", "ext"] {
        compiler.arg(format!("-I{}", include.join(subdirectory).display()));
    }
    if cfg!(target_os = "macos") {
        compiler.args(["-bundle", "-undefined", "dynamic_lookup"]);
    } else {
        compiler.arg("-shared");
    }
    let output = compiler
        .arg(source)
        .arg("-o")
        .arg(&object)
        .output()
        .expect("run the C compiler");
    assert!(
        output.status.success(),
        "compiling {name} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    object
}

/// The external tool `variable` names, else an executable `name` on `PATH`.
///
/// # Panics
///
/// When neither exists and `RIPHT_REQUIRE_TOOLS`, a comma-separated list of
/// tool names, names `name`.
pub fn external_tool(variable: &str, name: &str) -> Option<PathBuf> {
    let found = std::env::var_os(variable)
        .map(PathBuf::from)
        .or_else(|| on_path(&std::env::var_os("PATH")?, name));
    found_or_required(
        found,
        &std::env::var("RIPHT_REQUIRE_TOOLS").unwrap_or_default(),
        name,
        &format!("set {variable} or put {name} on PATH"),
    )
}

/// An executable `name` in one of the `PATH`-style list `path`'s directories.
fn on_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|directory| directory.join(name))
        .find(|candidate| fs::metadata(candidate).is_ok_and(|metadata| is_executable(&metadata)))
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

#[cfg(windows)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
}

/// `found`, else `None` once a note says how to provide `name`.
///
/// # Panics
///
/// When nothing was found and `required`, a comma-separated list of tool
/// names, names `name`.
#[allow(
    clippy::disallowed_macros,
    reason = "Test fixture reports unavailable test tools"
)]
fn found_or_required(
    found: Option<PathBuf>,
    required: &str,
    name: &str,
    remedy: &str,
) -> Option<PathBuf> {
    if found.is_none() {
        assert!(
            !required.split(',').any(|tool| tool.trim() == name),
            "RIPHT_REQUIRE_TOOLS requires {name}: {remedy}"
        );
        eprintln!("{name} not found: {remedy} to run the tests that need it");
    }
    found
}

/// Gives the owner write access to every directory: a Unix generation freezes
/// its directories.
#[cfg(unix)]
fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if !metadata.is_dir() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    for entry in fs::read_dir(path)? {
        make_tree_writable(&entry?.path())?;
    }

    Ok(())
}

/// Clears the read-only attribute from every file: a Windows generation freezes
/// its files.
#[cfg(windows)]
fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    } else if metadata.is_file() {
        let mut permissions = metadata.permissions();

        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the test removes the frozen tree it published"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }

    Ok(())
}

/// The structural check `ripht` applies to every generation: it loads as a PHP build.
pub fn ensure_php_build(path: &Path) -> Result<(), PhpBuildError> {
    PhpBuild::open(path).map(|_| ())
}

pub type FixtureStore = BuildStore<fn(&Path) -> Result<(), PhpBuildError>>;

#[cfg_attr(
    windows,
    allow(clippy::result_large_err, reason = "tests unwrap the store's error")
)]
pub fn open_store(root: &Path) -> Result<FixtureStore, BuildStoreError<PhpBuildError>> {
    let validator: fn(&Path) -> Result<(), PhpBuildError> = ensure_php_build;

    BuildStore::open(root, validator)
}

/// Builds a generation with `write` in a scratch directory and installs it into
/// the store at `store` through a real [`BuildStore`], so the result is a
/// content-addressed, frozen generation.
pub fn install_build<E: Debug + std::fmt::Display>(
    store: &Path,
    validator: impl Fn(&Path) -> Result<(), E>,
    activation: Option<BuildActivationMode>,
    write: impl FnOnce(&Path),
) -> BuildId {
    let source = tempfile::tempdir().unwrap();

    write(source.path());
    fs::create_dir_all(store).unwrap();

    let store = BuildStore::open(store, validator).unwrap();
    #[cfg(unix)]
    let outcome = match activation {
        Some(mode) => store.install_and_activate(source.path(), mode),
        None => store.install(source.path()),
    };
    #[cfg(not(unix))]
    let outcome = {
        assert!(activation.is_none(), "activation is Unix-only");
        store.install(source.path())
    };
    outcome.unwrap().build_id
}

/// Installs the generation `write` builds and makes it current.
pub fn install_current_build(store: &Path, write: impl FnOnce(&Path)) -> BuildId {
    install_build(
        store,
        ensure_php_build,
        Some(BuildActivationMode::ReplaceCurrent),
        write,
    )
}

/// Installs the generation `write` builds and leaves `current` alone.
pub fn install_unselected_build(store: &Path, write: impl FnOnce(&Path)) -> BuildId {
    install_build(store, ensure_php_build, None, write)
}

/// A generation whose tree digest depends on `variant`.
pub fn write_variant_bundle(root: &Path, variant: &str) {
    write_bundle_with_baseline(root, &[]);
    fs::write(root.join("variant"), variant).unwrap();
}

pub fn json_report(output: &Output, command: &str, ok: bool) -> serde_json::Value {
    assert!(
        output.stderr.is_empty(),
        "JSON mode emitted stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let keys = report
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from(["command", "data", "error", "ok", "schema", "schema_version"])
    );
    assert_eq!(report["schema"], "ripht.cli");
    assert_eq!(report["schema_version"], 3);
    assert_eq!(report["command"], command);
    assert_eq!(report["ok"], ok, "{report}");
    if ok {
        assert!(!report["data"].is_null());
        assert!(report["error"].is_null());
    } else {
        assert!(!report["error"].is_null());
        assert!(report["error"]["code"].is_string());
        assert!(report["error"]["message"].is_string());
        let error = report["error"].as_object().unwrap();
        let keys = error.keys().map(String::as_str).collect::<BTreeSet<_>>();
        assert_eq!(
            keys,
            BTreeSet::from(["code", "detail", "message", "next", "phase", "source"])
        );
        assert!(report["error"]["source"].is_string());
    }
    report
}

pub fn compatible_runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test target"),
    }
}

pub fn provider_execution_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        ("x86_64", "windows", _) => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test target"),
    }
}

pub fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    }
}

pub fn link_directives() -> Vec<String> {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];

    match std::env::consts::OS {
        "macos" => directives.extend([
            "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
            "rustc-link-lib=dylib=c++".to_string(),
            "rustc-link-lib=framework=CoreFoundation".to_string(),
            "rustc-link-lib=framework=CoreServices".to_string(),
            "rustc-link-lib=framework=SystemConfiguration".to_string(),
        ]),
        "linux" => directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
            "rustc-link-arg=-lstdc++".to_string(),
            "rustc-link-lib=dylib=c".to_string(),
            "rustc-link-lib=dylib=resolv".to_string(),
        ]),
        "windows" => {
            directives.push("rustc-link-arg={prefix}/lib/php8embed.lib".to_string());
            directives.extend(
                ripht_runtime_manifest::WINDOWS_REQUIRED_LINK_DIRECTIVES.map(str::to_string),
            );
        }
        _ => directives.push("rustc-link-arg={prefix}/lib/libphp.a".to_string()),
    }

    directives
}

pub fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

pub fn static_php_archive() -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();

    let body = b"fixture";
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "zend_jit.o/",
        0,
        0,
        0,
        "100644",
        body.len()
    );
    assert_eq!(header.len(), 60);
    archive.extend_from_slice(header.as_bytes());
    archive.extend_from_slice(body);

    if !body.len().is_multiple_of(2) {
        archive.push(b'\n');
    }

    archive
}

pub fn write_bundle(root: &Path) {
    write_bundle_with_worker_markers(root, None, None, None);
}

pub fn write_bundle_with_worker_marker(root: &Path, worker_marker: Option<&Path>) {
    write_bundle_with_worker_markers(root, worker_marker, None, None);
}

pub fn write_bundle_with_trace_markers(root: &Path, observer_marker: &Path, config_marker: &Path) {
    write_bundle_with_worker_markers(root, None, Some(observer_marker), Some(config_marker));
}

pub fn write_bundle_with_worker_markers(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
) {
    write_bundle_with_extensions(root, worker_marker, trace_marker, trace_config_marker, &[]);
}

/// Writes a bundle whose recipe requests `baseline` and whose build lock and
/// profile record each requested extension as bundled with the linked PHP.
pub fn write_bundle_with_baseline(root: &Path, baseline: &[&str]) {
    write_bundle_with_extensions(root, None, None, None, baseline);
}

pub fn write_bundle_with_extensions(
    root: &Path,
    worker_marker: Option<&Path>,
    trace_marker: Option<&Path>,
    trace_config_marker: Option<&Path>,
    baseline: &[&str],
) {
    // Read at compile time only when the fake worker is built, so a test binary
    // without the test-support feature still compiles this module.
    let Some(smoke_binary) = option_env!("CARGO_BIN_EXE_ripht-cli-test-worker") else {
        panic!("the fake worker is built with the test-support feature");
    };
    let smoke_binary = smoke_binary.replace('\'', "'\\''");
    let marker_line = worker_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("echo worker-started >> '{marker}'\n")
    });
    let trace_line = trace_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("printf '%s\\n' \"${{RIPHT_WORKER_FUNCTION_TRACING-unset}}\" >> '{marker}'\n")
    });
    let trace_config = trace_config_marker.map_or_else(String::new, |marker| {
        let marker = marker.to_string_lossy().replace('\'', "'\\''");
        format!("RIPHT_TEST_TRACE_CONFIG_MARKER='{marker}' ")
    });
    let worker = format!(
        "#!/bin/sh\n{marker_line}{trace_line}{trace_config}RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION={PHP_VERSION} exec '{smoke_binary}' --worker normal\n"
    );

    write_bundle_files(
        root,
        baseline,
        worker.as_bytes(),
        PHP_VERSION,
        compatible_runtime_target_triple(),
    );
}

/// Writes a bundle whose worker artifact is a copy of `worker`, the shape a
/// runtime takes when `ripht` itself is its worker, recording `php_version`.
pub fn write_bundle_with_worker_binary(root: &Path, worker: &Path, php_version: &str) {
    write_bundle_with_worker_binary_for_target(
        root,
        worker,
        php_version,
        compatible_runtime_target_triple(),
    );
}

pub fn write_bundle_with_worker_binary_for_target(
    root: &Path,
    worker: &Path,
    php_version: &str,
    target: &str,
) {
    write_bundle_files(root, &[], &fs::read(worker).unwrap(), php_version, target);
}

fn write_bundle_files(
    root: &Path,
    baseline: &[&str],
    worker: &[u8],
    php_version: &str,
    target: &str,
) {
    fs::create_dir_all(root.join("prefix/include/php/main")).unwrap();
    fs::create_dir_all(root.join("prefix/include/php/Zend")).unwrap();
    fs::create_dir_all(root.join("prefix/lib")).unwrap();
    // The header list comes from the contract, never restated here, so a header
    // the contract adds reaches this fixture.
    let windows_headers = if cfg!(windows) {
        ripht_runtime_manifest::WINDOWS_REQUIRED_PHP_HEADERS.as_slice()
    } else {
        &[]
    };
    for header in REQUIRED_PHP_HEADERS.iter().chain(windows_headers) {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    fs::write(
        root.join("prefix/include/php/main/php_version.h"),
        format!(
            "#define PHP_VERSION \"{php_version}\"\n#define PHP_VERSION_ID {}\n",
            PhpRelease::parse(php_version).unwrap().version_id()
        ),
    )
    .unwrap();
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .unwrap();
    let archive = static_php_archive();
    let library = ripht_runtime_manifest::php_static_library(std::env::consts::OS);
    fs::write(root.join("prefix").join(library), &archive).unwrap();
    let archive_digest = format!("{:x}", Sha256::digest(&archive));
    let runtime_target = RuntimeTargetTriple::new(target).unwrap();
    let recipe = RuntimeRecipe::builder(
        php_version,
        runtime_target.clone(),
        ExtensionInputs {
            baseline: baseline.iter().map(|name| name.to_string()).collect(),
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    );
    #[cfg(unix)]
    let recipe = recipe.sapi(BuildSapi::Cli);
    let recipe = recipe
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::PreferBinary)
        .build()
        .unwrap();
    let provider = ProviderPin::new(
        "test-provider",
        "1.0.0",
        RuntimeTargetTriple::new(provider_execution_target_triple()).unwrap(),
        "1".repeat(64),
    )
    .unwrap();
    let closure = BuiltExtensions::new(recipe.extensions().iter().map(|extension| {
        BuiltExtension::builtin(
            extension.name().clone(),
            extension.sources().iter().copied(),
            Some(php_version.to_string()),
        )
        .unwrap()
    }))
    .unwrap();
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider.clone(),
        closure.clone(),
        vec![
            ResolvedArtifact::new(
                "php",
                ResolvedArtifactKind::Source,
                "https://example.com/php.tar.gz",
                "2".repeat(64),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let build_lock_sha256 = build_lock.sha256().unwrap();
    let directives = link_directives();
    let link_plan_path = root.join("prefix/lib/ripht-link-plan.json");
    fs::write(
        &link_plan_path,
        serde_json::json!({
            "schema_version": ripht_runtime_manifest::LINK_PLAN_SCHEMA_VERSION,
            "target": {
                "os": runtime_target.os().unwrap(),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": library,
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": php_version,
                "php_tarball": format!("php-{php_version}.tar.xz"),
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": &build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256()
            }
        })
        .to_string(),
    )
    .unwrap();
    let link_plan_digest = format!("{:x}", Sha256::digest(fs::read(link_plan_path).unwrap()));
    fs::write(root.join(WORKER), worker).unwrap();
    #[cfg(unix)]
    {
        fs::write(
            root.join(PHP),
            br#"#!/bin/sh
[ -z "$RIPHT_TEST_PHP" ] || exec "$RIPHT_TEST_PHP" "$@"
printf '%s\n' "$@" > "$RIPHT_TEST_PHP_ARGS"
cat "$RIPHT_TEST_COMPOSER_OUTPUT"
exit "${RIPHT_TEST_PHP_EXIT:-0}"
"#,
        )
        .unwrap();
        for path in [root.join(WORKER), root.join(PHP)] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
    let worker_digest = format!("{:x}", Sha256::digest(fs::read(root.join(WORKER)).unwrap()));
    let php_digest = format!("{:x}", Sha256::digest(fs::read(root.join(PHP)).unwrap()));
    let runtime = RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: "sha256:runtime".into(),
        build_lock_sha256: (&build_lock_sha256).into(),
        php_version: php_version.into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: runtime_target,
        extensions: closure,
        artifacts: RuntimeArtifacts::new("prefix", WORKER, PHP).unwrap(),
        artifact_digests: RuntimeArtifactDigests::new(&worker_digest, &php_digest).unwrap(),
        provenance: RuntimeProvenance::new(provider.provider())
            .unwrap()
            .with_provider_version(provider.version())
            .unwrap()
            .with_link_plan_digest(&link_plan_digest)
            .unwrap(),
    })
    .unwrap();
    let notice = b"PHP fixture license\n";
    let notice_name = "php_LICENSE.txt";
    let licenses = RuntimeLicenseManifest::new(
        &runtime,
        provider,
        vec![
            RuntimeLicenseEntry::new(
                "php",
                "PHP-3.01",
                notice_name,
                format!("{:x}", Sha256::digest(notice)),
            )
            .unwrap(),
        ],
    )
    .unwrap();

    fs::write(root.join("ripht-recipe.json"), recipe.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-build-lock.json"),
        build_lock.to_json().unwrap(),
    )
    .unwrap();
    fs::write(root.join("ripht-runtime.json"), runtime.to_json().unwrap()).unwrap();
    fs::write(
        root.join("ripht-licenses.json"),
        licenses.to_json().unwrap(),
    )
    .unwrap();
    fs::create_dir(root.join("notices")).unwrap();
    fs::write(root.join("notices").join(notice_name), notice).unwrap();
}

/// Rewrites a bundle's link plan as another Ripht staged it, under link plan
/// schema `schema`.
pub fn stage_under_schema(root: &Path, schema: u32) {
    let plan_path = root.join("prefix/lib/ripht-link-plan.json");
    let mut plan: serde_json::Value =
        serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
    plan["schema_version"] = schema.into();
    let plan = serde_json::to_vec(&plan).unwrap();
    fs::write(&plan_path, &plan).unwrap();

    let metadata_path = root.join("ripht-runtime.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    metadata["provenance"]["link_plan_digest"] = format!("{:x}", Sha256::digest(&plan)).into();
    let runtime = RuntimeProfile::from_json(&metadata.to_string()).unwrap();
    let licenses_path = root.join("ripht-licenses.json");
    let licenses =
        RuntimeLicenseManifest::from_json(&fs::read_to_string(&licenses_path).unwrap()).unwrap();
    let licenses = RuntimeLicenseManifest::new(
        &runtime,
        licenses.provider().clone(),
        licenses.artifacts().to_vec(),
    )
    .unwrap();
    fs::write(metadata_path, runtime.to_json().unwrap()).unwrap();
    fs::write(licenses_path, licenses.to_json().unwrap()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_tool_is_skipped_unless_required() {
        for required in ["", "phpunit", "composer-x,phpunit"] {
            assert_eq!(
                found_or_required(None, required, "composer", "set RIPHT_COMPOSER"),
                None
            );
        }
    }

    #[test]
    #[should_panic(expected = "RIPHT_REQUIRE_TOOLS requires composer: set RIPHT_COMPOSER")]
    fn an_absent_required_tool_fails() {
        found_or_required(None, "phpunit, composer", "composer", "set RIPHT_COMPOSER");
    }

    #[test]
    fn a_found_tool_is_used_whether_required_or_not() {
        let tool = PathBuf::from("/tools/composer.phar");
        for required in ["", "composer", "phpunit,composer"] {
            assert_eq!(
                found_or_required(
                    Some(tool.clone()),
                    required,
                    "composer",
                    "set RIPHT_COMPOSER"
                ),
                Some(tool.clone())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_variable_names_the_tool_before_path() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        assert!(home.is_some());
        assert_eq!(external_tool("HOME", "sh"), home);
    }

    #[cfg(unix)]
    #[test]
    fn path_holds_only_executable_files() {
        let directory = tempfile::tempdir().unwrap();
        let [plain, executable, nested] = ["plain", "executable", "nested"].map(|name| {
            let path = directory.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        });
        fs::write(plain.join("tool"), "").unwrap();
        fs::write(executable.join("tool"), "").unwrap();
        fs::set_permissions(executable.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(nested.join("tool")).unwrap();
        let path = |directories: &[&Path]| std::env::join_paths(directories).unwrap();

        assert_eq!(
            on_path(&path(&[&plain, &nested, &executable]), "tool"),
            Some(executable.join("tool"))
        );
        assert_eq!(on_path(&path(&[&plain, &nested]), "tool"), None);
        assert_eq!(on_path(&path(&[&executable]), "other"), None);
    }
}
