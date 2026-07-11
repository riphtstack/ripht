use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io::{self, BufReader, Read},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use cargo_metadata::{Message, MetadataCommand, TargetKind};
use clap::{Args, Parser, Subcommand};
use serde::Deserialize;

const DEFAULT_REQUESTS: u64 = 1_000;
const DEFAULT_RIPHT_PORT: u16 = 19_088;
const DEFAULT_PHP_PORT: u16 = 19_089;
const WARMUP_REQUESTS: u64 = 25;
const READINESS_ATTEMPTS: usize = 200;
const READINESS_DELAY: Duration = Duration::from_millis(25);

type DynResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Parser)]
#[command(about = "Ripht workspace automation")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Exercise and benchmark the real HTTP response-sink path.
    SinkHttpLatency(SinkHttpLatency),
}

#[derive(Debug, Args)]
struct SinkHttpLatency {
    #[arg(long, default_value_t = DEFAULT_REQUESTS, value_parser = parse_nonzero_u64)]
    requests: u64,

    #[arg(long, default_value_t = DEFAULT_RIPHT_PORT, value_parser = parse_nonzero_u16)]
    ripht_port: u16,

    #[arg(long, default_value_t = DEFAULT_PHP_PORT, value_parser = parse_nonzero_u16)]
    php_port: u16,

    /// Use an existing sink-http executable instead of building one.
    #[arg(long)]
    binary: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct OhaReport {
    summary: OhaSummary,
    #[serde(rename = "statusCodeDistribution")]
    status_code_distribution: BTreeMap<String, u64>,
    #[serde(rename = "latencyPercentiles")]
    latency_percentiles: LatencyPercentiles,
}

#[derive(Debug, Deserialize)]
struct OhaSummary {
    average: f64,
    #[serde(rename = "successRate")]
    success_rate: f64,
}

#[derive(Debug, Deserialize)]
struct LatencyPercentiles {
    p50: f64,
    p95: f64,
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        command.spawn().map(|child| Self { child: Some(child) })
    }

    fn wait_interruptible(&mut self, cancelled: &AtomicBool) -> io::Result<ExitStatus> {
        loop {
            let child = self.child.as_mut().expect("child is owned until wait");
            if let Some(status) = child.try_wait()? {
                self.child = None;
                return Ok(status);
            }
            if cancelled.load(Ordering::SeqCst) {
                self.terminate()?;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn terminate(&mut self) -> io::Result<()> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        if child.try_wait()?.is_some() {
            self.child = None;
            return Ok(());
        }
        let kill_result = child.kill();
        let wait_result = child.wait();
        if wait_result.is_ok() {
            self.child = None;
            return Ok(());
        }
        let wait_error = wait_result.expect_err("failed wait has an error");
        match kill_result {
            Ok(()) => Err(wait_error),
            Err(kill_error) => Err(io::Error::other(format!(
                "failed to terminate child ({kill_error}) and wait for it ({wait_error})"
            ))),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> DynResult<()> {
    match cli.command {
        Task::SinkHttpLatency(args) => run_sink_http_latency(args),
    }
}

fn run_sink_http_latency(args: SinkHttpLatency) -> DynResult<()> {
    validate_ports(args.ripht_port, args.php_port)?;
    for prerequisite in ["php", "curl", "oha"] {
        require_command(prerequisite)?;
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancelled);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))?;

    let workspace = workspace_root()?;
    let temp = tempfile::tempdir()?;
    let binary = match args.binary {
        Some(binary) => validate_binary(binary)?,
        None => build_sink_http(&workspace, temp.path(), &cancelled)?,
    };
    let app_root = write_fixture(temp.path())?;

    let ripht_log = temp.path().join("ripht.log");
    let php_log = temp.path().join("php.log");
    let mut ripht = spawn_server(
        &binary,
        &[
            "--addr",
            &format!("127.0.0.1:{}", args.ripht_port),
            "--root",
        ],
        Some(&app_root),
        &ripht_log,
    )?;
    let mut php = spawn_server(
        Path::new("php"),
        &["-S", &format!("127.0.0.1:{}", args.php_port)],
        Some(&app_root.join("public/index.php")),
        &php_log,
    )?;

    let ripht_url = format!("http://127.0.0.1:{}/ordinary", args.ripht_port);
    let php_url = format!("http://127.0.0.1:{}/ordinary", args.php_port);
    if let Err(error) = wait_ready(&ripht_url, &cancelled) {
        print_log("Ripht", &ripht_log);
        return Err(error);
    }
    if let Err(error) = wait_ready(&php_url, &cancelled) {
        print_log("php-S", &php_log);
        return Err(error);
    }

    smoke_test(args.ripht_port, temp.path())?;
    run_oha(WARMUP_REQUESTS, &ripht_url, None, &cancelled)?;
    run_oha(WARMUP_REQUESTS, &php_url, None, &cancelled)?;

    let ripht_result = temp.path().join("ripht.json");
    let php_result = temp.path().join("php.json");
    run_oha(args.requests, &ripht_url, Some(&ripht_result), &cancelled)?;
    run_oha(args.requests, &php_url, Some(&php_result), &cancelled)?;

    let ripht_report = read_report(&ripht_result, args.requests)?;
    let php_report = read_report(&php_result, args.requests)?;
    evaluate_reports(&ripht_report, &php_report)?;

    ripht.terminate()?;
    php.terminate()?;
    Ok(())
}

fn parse_nonzero_u64(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| "expected a positive integer".to_owned())
        .and_then(|value| {
            (value > 0)
                .then_some(value)
                .ok_or_else(|| "value must be greater than zero".to_owned())
        })
}

fn parse_nonzero_u16(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| "expected a port between 1 and 65535".to_owned())
        .and_then(|value| {
            (value > 0)
                .then_some(value)
                .ok_or_else(|| "port must be greater than zero".to_owned())
        })
}

fn validate_ports(ripht: u16, php: u16) -> DynResult<()> {
    if ripht == php {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Ripht and php-S ports must differ",
        )
        .into());
    }
    for port in [ripht, php] {
        TcpListener::bind(("127.0.0.1", port)).map_err(|error| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("port {port} is unavailable: {error}"),
            )
        })?;
    }
    Ok(())
}

fn require_command(name: &str) -> DynResult<()> {
    let status = Command::new(name)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing required command {name}: {error}"),
            )
        })?;
    if !status.success() {
        return Err(
            io::Error::other(format!("required command {name} failed its version check")).into(),
        );
    }
    Ok(())
}

fn workspace_root() -> DynResult<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("xtask has no workspace parent").into())
}

fn validate_binary(binary: PathBuf) -> DynResult<PathBuf> {
    let binary = fs::canonicalize(binary)?;
    let metadata = fs::metadata(&binary)?;
    if !metadata.is_file() || !is_executable(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("binary is not executable: {}", binary.display()),
        )
        .into());
    }
    Ok(binary)
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
    true
}

fn build_sink_http(workspace: &Path, temp: &Path, cancelled: &AtomicBool) -> DynResult<PathBuf> {
    let package_id = MetadataCommand::new()
        .current_dir(workspace)
        .no_deps()
        .exec()?
        .packages
        .into_iter()
        .find(|package| package.name == "ripht-server-sapi")
        .map(|package| package.id.repr)
        .ok_or_else(|| io::Error::other("workspace has no ripht-server-sapi package"))?;
    let messages = temp.join("cargo-messages.json");
    let stdout = File::create(&messages)?;
    let mut command = Command::new("cargo");
    command
        .current_dir(workspace)
        .args([
            "build",
            "--release",
            "--package",
            "ripht-server-sapi",
            "--example",
            "sink-http",
            "--message-format=json-render-diagnostics",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout));
    let status = ChildGuard::spawn(&mut command)?.wait_interruptible(cancelled)?;
    if !status.success() {
        return Err(
            io::Error::other(format!("release sink-http build failed with {status}")).into(),
        );
    }
    find_sink_http_artifact(&messages, &package_id)
}

fn find_sink_http_artifact(messages: &Path, package_id: &str) -> DynResult<PathBuf> {
    let reader = BufReader::new(File::open(messages)?);
    for message in Message::parse_stream(reader) {
        let Message::CompilerArtifact(artifact) = message? else {
            continue;
        };
        if artifact.package_id.repr == package_id
            && artifact.target.name == "sink-http"
            && artifact.target.kind.contains(&TargetKind::Example)
            && let Some(executable) = artifact.executable
        {
            return Ok(executable.into_std_path_buf());
        }
    }
    Err(io::Error::other("Cargo did not report the sink-http executable").into())
}

fn write_fixture(temp: &Path) -> DynResult<PathBuf> {
    let app = temp.join("app");
    let public = app.join("public");
    fs::create_dir_all(&public)?;
    fs::write(
        public.join("index.php"),
        r#"<?php
if (parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH) === '/sse') {
    header('Content-Type: text/event-stream');
    echo "data: first\n\n";
    flush();
    echo "data: second\n\n";
    flush();
    return;
}
header('Content-Type: text/plain');
header('X-Sink-Mode: buffered');
echo 'sink-http';
"#,
    )?;
    Ok(app)
}

fn spawn_server(
    program: &Path,
    arguments: &[&str],
    final_path: Option<&Path>,
    log: &Path,
) -> DynResult<ChildGuard> {
    let stdout = File::create(log)?;
    let stderr = stdout.try_clone()?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if let Some(path) = final_path {
        command.arg(path);
    }
    Ok(ChildGuard::spawn(&mut command)?)
}

fn wait_ready(url: &str, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if Command::new("curl")
            .args(["--fail", "--silent", "--output", "/dev/null", url])
            .status()
            .is_ok_and(|status| status.success())
        {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("server did not become ready: {url}"),
    )
    .into())
}

fn smoke_test(port: u16, temp: &Path) -> DynResult<()> {
    let headers = temp.join("ordinary.headers");
    let ordinary = Command::new("curl")
        .args(["--fail", "--silent", "--dump-header"])
        .arg(&headers)
        .arg(format!("http://127.0.0.1:{port}/ordinary"))
        .output()?;
    require_success("Ripht ordinary smoke", &ordinary.status)?;
    if ordinary.stdout != b"sink-http" {
        return Err(io::Error::other("Ripht ordinary body smoke failed").into());
    }
    let header_text = fs::read_to_string(headers)?;
    if !header_text
        .lines()
        .any(|line| line.eq_ignore_ascii_case("x-sink-mode: buffered"))
    {
        return Err(io::Error::other("Ripht ordinary header smoke failed").into());
    }

    let sse = Command::new("curl")
        .args(["--fail", "--silent", "--no-buffer"])
        .arg(format!("http://127.0.0.1:{port}/sse"))
        .output()?;
    require_success("Ripht SSE smoke", &sse.status)?;
    if sse.stdout != b"data: first\n\ndata: second\n\n" {
        return Err(io::Error::other("Ripht SSE smoke failed").into());
    }
    Ok(())
}

fn run_oha(
    requests: u64,
    url: &str,
    output: Option<&Path>,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let mut command = Command::new("oha");
    command
        .env("NO_COLOR", "true")
        .args(["-n", &requests.to_string(), "-c", "1", "--no-tui"])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    match output {
        Some(path) => {
            command
                .args(["--output-format", "json"])
                .arg(url)
                .stdout(Stdio::from(File::create(path)?));
        }
        None => {
            command
                .args(["--output-format", "quiet"])
                .arg(url)
                .stdout(Stdio::null());
        }
    }
    let status = ChildGuard::spawn(&mut command)?.wait_interruptible(cancelled)?;
    require_success("oha", &status)
}

fn require_success(name: &str, status: &ExitStatus) -> DynResult<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{name} failed with {status}")).into())
    }
}

fn read_report(path: &Path, expected_requests: u64) -> DynResult<OhaReport> {
    let report: OhaReport = serde_json::from_reader(File::open(path)?)?;
    validate_report(&report, expected_requests)?;
    Ok(report)
}

fn validate_report(report: &OhaReport, expected_requests: u64) -> DynResult<()> {
    if report.summary.success_rate != 1.0
        || report.status_code_distribution.get("200") != Some(&expected_requests)
        || report.status_code_distribution.values().sum::<u64>() != expected_requests
    {
        return Err(
            io::Error::other("benchmark did not complete with 100% HTTP 200 responses").into(),
        );
    }
    for value in [
        report.summary.average,
        report.latency_percentiles.p50,
        report.latency_percentiles.p95,
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(io::Error::other("benchmark contains an invalid latency").into());
        }
    }
    Ok(())
}

fn evaluate_reports(ripht: &OhaReport, php: &OhaReport) -> DynResult<()> {
    let mean_limit = (3.0 * php.summary.average).max(0.000_75);
    let p95_limit = (3.0 * php.latency_percentiles.p95).max(0.002);
    println!(
        "ripht mean={:.3}ms p50={:.3}ms p95={:.3}ms",
        milliseconds(ripht.summary.average),
        milliseconds(ripht.latency_percentiles.p50),
        milliseconds(ripht.latency_percentiles.p95),
    );
    println!(
        "php-s mean={:.3}ms p50={:.3}ms p95={:.3}ms",
        milliseconds(php.summary.average),
        milliseconds(php.latency_percentiles.p50),
        milliseconds(php.latency_percentiles.p95),
    );
    println!(
        "limits mean={:.3}ms p95={:.3}ms",
        milliseconds(mean_limit),
        milliseconds(p95_limit),
    );
    if ripht.summary.average > mean_limit {
        return Err(io::Error::other("Ripht mean latency gate failed").into());
    }
    if ripht.latency_percentiles.p95 > p95_limit {
        return Err(io::Error::other("Ripht p95 latency gate failed").into());
    }
    Ok(())
}

fn milliseconds(seconds: f64) -> f64 {
    seconds * 1_000.0
}

fn check_cancelled(cancelled: &AtomicBool) -> DynResult<()> {
    if cancelled.load(Ordering::SeqCst) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled").into())
    } else {
        Ok(())
    }
}

fn print_log(name: &str, path: &Path) {
    let mut contents = String::new();
    if File::open(path)
        .and_then(|mut file| file.read_to_string(&mut contents))
        .is_ok()
        && !contents.is_empty()
    {
        eprintln!("{name} startup log:\n{contents}");
    }
}

#[cfg(test)]
mod tests {
    use std::{env, process::Command, sync::atomic::AtomicBool, time::Duration};

    use clap::Parser;
    use tempfile::NamedTempFile;

    use super::*;

    fn report(average: f64, p50: f64, p95: f64, requests: u64) -> OhaReport {
        OhaReport {
            summary: OhaSummary {
                average,
                success_rate: 1.0,
            },
            status_code_distribution: BTreeMap::from([("200".to_owned(), requests)]),
            latency_percentiles: LatencyPercentiles { p50, p95 },
        }
    }

    #[test]
    fn cli_defaults_are_stable() {
        let cli = Cli::try_parse_from(["xtask", "sink-http-latency"]).unwrap();
        let Task::SinkHttpLatency(args) = cli.command;
        assert_eq!(args.requests, DEFAULT_REQUESTS);
        assert_eq!(args.ripht_port, DEFAULT_RIPHT_PORT);
        assert_eq!(args.php_port, DEFAULT_PHP_PORT);
        assert!(args.binary.is_none());
    }

    #[test]
    fn cli_rejects_zero_values() {
        for arguments in [
            ["xtask", "sink-http-latency", "--requests", "0"],
            ["xtask", "sink-http-latency", "--ripht-port", "0"],
            ["xtask", "sink-http-latency", "--php-port", "0"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn equal_ports_are_rejected() {
        assert!(validate_ports(19_088, 19_088).is_err());
    }

    #[test]
    fn report_requires_only_successful_200_responses() {
        let mut value = report(0.001, 0.001, 0.001, 10);
        assert!(validate_report(&value, 10).is_ok());
        value.summary.success_rate = 0.9;
        assert!(validate_report(&value, 10).is_err());
        value.summary.success_rate = 1.0;
        value.status_code_distribution.insert("500".to_owned(), 1);
        assert!(validate_report(&value, 10).is_err());
        value.status_code_distribution = BTreeMap::from([("200".to_owned(), 10)]);
        value.summary.average = -0.001;
        assert!(validate_report(&value, 10).is_err());
        value.summary.average = f64::INFINITY;
        assert!(validate_report(&value, 10).is_err());
    }

    #[test]
    fn thresholds_accept_the_boundary_and_reject_excess() {
        let php = report(0.000_1, 0.000_1, 0.000_1, 10);
        assert!(evaluate_reports(&report(0.000_75, 0.001, 0.002, 10), &php).is_ok());
        assert!(evaluate_reports(&report(0.000_751, 0.001, 0.002, 10), &php).is_err());
        assert!(evaluate_reports(&report(0.000_75, 0.001, 0.002_001, 10), &php).is_err());
    }

    #[test]
    fn typed_oha_json_is_parsed() {
        let json = r#"{
            "summary":{"average":0.001,"successRate":1.0},
            "statusCodeDistribution":{"200":10},
            "latencyPercentiles":{"p50":0.0008,"p95":0.0015}
        }"#;
        let parsed: OhaReport = serde_json::from_str(json).unwrap();
        assert!(validate_report(&parsed, 10).is_ok());
    }

    #[test]
    fn cargo_artifact_selection_uses_the_sink_example() {
        const PACKAGE_ID: &str = "path+file:///tmp#ripht-server-sapi@0.1.0";
        let mut messages = NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut messages,
            br#"{"reason":"compiler-artifact","package_id":"path+file:///tmp#wrong@0.1.0","manifest_path":"/tmp/wrong/Cargo.toml","target":{"kind":["example"],"crate_types":["bin"],"name":"sink-http","src_path":"/tmp/wrong/sink-http.rs","edition":"2024","doc":false,"doctest":false,"test":false},"profile":{"opt_level":"3","debuginfo":0,"debug_assertions":false,"overflow_checks":false,"test":false},"features":[],"filenames":["/tmp/wrong/sink-http"],"executable":"/tmp/wrong/sink-http","fresh":false}
{"reason":"compiler-artifact","package_id":"path+file:///tmp#ripht-server-sapi@0.1.0","manifest_path":"/tmp/Cargo.toml","target":{"kind":["example"],"crate_types":["bin"],"name":"sink-http","src_path":"/tmp/sink-http.rs","edition":"2024","doc":false,"doctest":false,"test":false},"profile":{"opt_level":"3","debuginfo":0,"debug_assertions":false,"overflow_checks":false,"test":false},"features":[],"filenames":["/tmp/sink-http"],"executable":"/tmp/sink-http","fresh":false}
"#,
        )
        .unwrap();
        assert_eq!(
            find_sink_http_artifact(messages.path(), PACKAGE_ID).unwrap(),
            PathBuf::from("/tmp/sink-http")
        );
    }

    #[test]
    fn cancelled_child_guard_terminates_and_reaps_the_owned_child() {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "tests::child_guard_helper", "--nocapture"])
            .env("RIPHT_XTASK_CHILD_HELPER", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ChildGuard::spawn(&mut command).unwrap();
        thread::sleep(Duration::from_millis(50));
        let error = child
            .wait_interruptible(&AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(child.child.is_none());
    }

    #[test]
    fn child_guard_helper() {
        if env::var_os("RIPHT_XTASK_CHILD_HELPER").is_some() {
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn missing_supplied_binary_is_rejected() {
        assert!(validate_binary(PathBuf::from("missing-sink-http-binary")).is_err());
    }
}
