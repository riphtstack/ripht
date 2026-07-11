use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cargo_metadata::{Message, MetadataCommand, TargetKind};
use clap::{Args, Parser, Subcommand};
use ripht_server::WorkerResponseFrame;
use serde::Deserialize;
use socket2::SockRef;

const DEFAULT_REQUESTS: u64 = 1_000;
const DEFAULT_RIPHT_PORT: u16 = 19_088;
const DEFAULT_PHP_PORT: u16 = 19_089;
const DEFAULT_FINISH_PORT: u16 = 19_090;
const DEFAULT_NGINX_RIPHT_PORT: u16 = 19_090;
const DEFAULT_NGINX_PORT: u16 = 19_091;
const DEFAULT_HOLD_MS: u64 = 100;
const DEFAULT_NGINX_IMAGE: &str = "docker.io/library/nginx:1.28.3-alpine3.23@sha256:a8b39bd9cf0f83869a2162827a0caf6137ddf759d50a171451b335cecc87d236";
const WARMUP_REQUESTS: u64 = 25;
const READINESS_ATTEMPTS: usize = 200;
const READINESS_DELAY: Duration = Duration::from_millis(25);
static CONTAINER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

type DynResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Parser)]
#[command(about = "Ripht workspace automation")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Prove early HTTP completion while PHP retains its worker lease.
    FinishHttp(FinishHttp),
    /// Prove Ripht lifecycle behavior through an isolated nginx reverse proxy.
    NginxProxy(NginxProxy),
    /// Exercise and benchmark the real HTTP response-sink path.
    SinkHttpLatency(SinkHttpLatency),
}

#[derive(Debug, Args)]
struct NginxProxy {
    #[arg(long, default_value_t = DEFAULT_NGINX_RIPHT_PORT, value_parser = parse_nonzero_u16)]
    ripht_port: u16,

    #[arg(long, default_value_t = DEFAULT_NGINX_PORT, value_parser = parse_nonzero_u16)]
    nginx_port: u16,

    /// Use an existing sink-http executable instead of building one.
    #[arg(long)]
    binary: Option<PathBuf>,

    /// Minimum observation window during which the worker must remain occupied.
    #[arg(long, default_value_t = DEFAULT_HOLD_MS, value_parser = parse_proxy_hold_ms)]
    hold_ms: u64,

    #[arg(long, default_value = DEFAULT_NGINX_IMAGE)]
    nginx_image: String,
}

#[derive(Debug, Args)]
struct FinishHttp {
    #[arg(long, default_value_t = DEFAULT_FINISH_PORT, value_parser = parse_nonzero_u16)]
    ripht_port: u16,

    /// Use an existing sink-http executable instead of building one.
    #[arg(long)]
    binary: Option<PathBuf>,

    /// Minimum observation window during which the worker must remain occupied.
    #[arg(long, default_value_t = DEFAULT_HOLD_MS, value_parser = parse_nonzero_u64)]
    hold_ms: u64,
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
    release_on_terminate: Option<PathBuf>,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        command.spawn().map(|child| Self {
            child: Some(child),
            release_on_terminate: None,
        })
    }

    fn release_on_terminate(&mut self, path: PathBuf) {
        self.release_on_terminate = Some(path);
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

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let child = self.child.as_mut().expect("child is owned until wait");
        let status = child.try_wait()?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    fn terminate(&mut self) -> io::Result<()> {
        let release_result = self
            .release_on_terminate
            .take()
            .map_or(Ok(()), |path| fs::write(path, b"release"));
        let Some(child) = self.child.as_mut() else {
            return release_result;
        };
        if child.try_wait()?.is_some() {
            self.child = None;
            return release_result;
        }
        let kill_result = child.kill();
        let wait_result = child.wait();
        if wait_result.is_ok() {
            self.child = None;
            return release_result;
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
        Task::FinishHttp(args) => run_finish_http(args),
        Task::NginxProxy(args) => run_nginx_proxy(args),
        Task::SinkHttpLatency(args) => run_sink_http_latency(args),
    }
}

fn run_finish_http(args: FinishHttp) -> DynResult<()> {
    validate_port(args.ripht_port)?;
    require_command("curl")?;

    let cancelled = cancellation_flag()?;
    let workspace = workspace_root()?;
    let temp = tempfile::tempdir()?;
    let binary = match args.binary {
        Some(binary) => validate_binary(binary)?,
        None => build_sink_http(&workspace, temp.path(), &cancelled)?,
    };
    let fixture = write_finish_fixture(temp.path())?;
    let report_file = temp.path().join("request-done.jsonl");
    let ripht_log = temp.path().join("ripht.log");
    let app_root = fixture
        .app_root
        .to_str()
        .ok_or("fixture root is not UTF-8")?;
    let report_path = report_file.to_str().ok_or("report path is not UTF-8")?;
    let mut ripht = spawn_server(
        &binary,
        &[
            "--addr",
            &format!("127.0.0.1:{}", args.ripht_port),
            "--root",
            app_root,
            "--report-file",
            report_path,
        ],
        None,
        &ripht_log,
    )?;
    ripht.release_on_terminate(fixture.release.clone());
    if let Err(error) = wait_tcp_ready(args.ripht_port, &cancelled) {
        print_log("Ripht", &ripht_log);
        return Err(error);
    }

    let finish_body = temp.path().join("finish.body");
    let finish_headers = temp.path().join("finish.headers");
    let mut finish = spawn_curl(
        &format!("http://127.0.0.1:{}/finish", args.ripht_port),
        &finish_body,
        Some(&finish_headers),
    )?;
    require_success(
        "early-finish request",
        &finish.wait_interruptible(&cancelled)?,
    )?;
    validate_finished_response(&finish_body, &finish_headers)?;
    wait_for_path(&fixture.started, "continuation-start marker", &cancelled)?;
    require_absent(&fixture.completed, "continuation-complete marker")?;
    require_no_report(&report_file)?;

    let probe_body = temp.path().join("probe.body");
    let mut probe = spawn_curl(
        &format!("http://127.0.0.1:{}/probe", args.ripht_port),
        &probe_body,
        None,
    )?;
    wait_observation_window(Duration::from_millis(args.hold_ms), &cancelled)?;
    if probe.try_wait()?.is_some() {
        return Err(io::Error::other(
            "probe completed while post-finish PHP still held the worker",
        )
        .into());
    }

    fs::write(&fixture.release, b"release")?;
    wait_for_path(
        &fixture.completed,
        "continuation-complete marker",
        &cancelled,
    )?;
    let frame = wait_for_early_report(&report_file, &cancelled)?;
    validate_early_report(&frame)?;
    require_success("queued probe", &probe.wait_interruptible(&cancelled)?)?;
    if fs::read(&probe_body)? != b"probe" {
        return Err(io::Error::other("queued probe returned an unexpected body").into());
    }
    wait_for_report_pair(&report_file, &cancelled)?;
    ripht.terminate()?;
    let frames = read_response_frames_strict(&report_file)?;
    validate_report_pair(&frames)?;
    println!(
        "finish-http proved early response completion and worker occupancy for at least {}ms",
        args.hold_ms
    );
    Ok(())
}

struct ContainerGuard {
    locator: Option<String>,
}

impl ContainerGuard {
    fn create(arguments: &[String], cancelled: &AtomicBool) -> DynResult<Self> {
        let name = format!(
            "ripht-nginx-proof-{}-{}",
            std::process::id(),
            CONTAINER_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let mut guard = Self {
            locator: Some(name.clone()),
        };
        let mut command = Command::new("docker");
        command.args(["create", "--name", &name]).args(arguments);
        let output = run_command_capture(&mut command, cancelled, "docker create")?;
        require_output_success("docker create", &output)?;
        let id = String::from_utf8(output.stdout)?.trim().to_owned();
        validate_container_id(&id)?;
        guard.locator = Some(id);

        Ok(guard)
    }

    fn id(&self) -> &str {
        self.locator
            .as_deref()
            .expect("container is owned until removal")
    }

    fn start_attached(&self, cancelled: &AtomicBool) -> DynResult<CommandOutput> {
        let mut command = Command::new("docker");
        command.args(["start", "--attach", self.id()]);
        run_command_capture(&mut command, cancelled, "docker start --attach")
    }

    fn start(&self, cancelled: &AtomicBool) -> DynResult<()> {
        let mut command = Command::new("docker");
        command.args(["start", self.id()]);
        let output = run_command_capture(&mut command, cancelled, "docker start")?;
        require_output_success("docker start", &output)
    }

    fn remove(&mut self) -> DynResult<()> {
        let Some(locator) = self.locator.as_deref() else {
            return Ok(());
        };
        let status = Command::new("docker")
            .args(["rm", "--force", locator])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()?;
        self.record_removal(status)
    }

    fn record_removal(&mut self, status: ExitStatus) -> DynResult<()> {
        require_success("docker rm --force", &status)?;
        self.locator = None;
        Ok(())
    }
}

struct CommandOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_command_capture(
    command: &mut Command,
    cancelled: &AtomicBool,
    name: &str,
) -> DynResult<CommandOutput> {
    check_cancelled(cancelled)?;
    let temp = tempfile::tempdir()?;
    let stdout_path = temp.path().join("stdout");
    let stderr_path = temp.path().join("stderr");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(&stdout_path)?))
        .stderr(Stdio::from(File::create(&stderr_path)?));
    let status = ChildGuard::spawn(command)?.wait_interruptible(cancelled)?;
    let stdout = fs::read(stdout_path)?;
    let stderr = fs::read(stderr_path)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, format!("{name} cancelled")).into());
    }
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn require_output_success(name: &str, output: &CommandOutput) -> DynResult<()> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!(
        "{name} failed with {}: {}",
        output.status,
        stderr.trim()
    ))
    .into())
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

struct ProxyFixture {
    app_root: PathBuf,
    finish_on_started: PathBuf,
    finish_on_release: PathBuf,
    finish_on_completed: PathBuf,
    finish_off_started: PathBuf,
    finish_off_release: PathBuf,
    finish_off_completed: PathBuf,
    upload_dispatched: PathBuf,
}

fn run_nginx_proxy(args: NginxProxy) -> DynResult<()> {
    validate_ports_named(args.ripht_port, args.nginx_port, "Ripht", "nginx")?;
    require_command("curl")?;
    validate_nginx_image(&args.nginx_image)?;

    let cancelled = cancellation_flag()?;
    require_docker_20_10(&cancelled)?;
    let workspace = workspace_root()?;
    let temp = tempfile::tempdir()?;
    let proof_root = fs::canonicalize(temp.path())?;
    let binary = match args.binary {
        Some(binary) => validate_binary(binary)?,
        None => build_sink_http(&workspace, temp.path(), &cancelled)?,
    };
    let fixture = write_proxy_fixture(temp.path(), args.hold_ms)?;
    let report_file = temp.path().join("request-done.jsonl");
    let ripht_log = temp.path().join("ripht.log");
    let nginx_log = temp.path().join("nginx-access.log");
    for directory in ["client-temp", "proxy-temp"] {
        fs::create_dir(temp.path().join(directory))?;
    }
    fs::write(temp.path().join("nginx.conf"), render_nginx_config())?;
    fs::write(
        temp.path().join("proxy.conf"),
        render_proxy_config(args.ripht_port),
    )?;

    let mut ripht = spawn_server(
        &binary,
        &[
            "--addr",
            &format!("0.0.0.0:{}", args.ripht_port),
            "--root",
            fixture
                .app_root
                .to_str()
                .ok_or("fixture root is not UTF-8")?,
            "--report-file",
            report_file.to_str().ok_or("report path is not UTF-8")?,
        ],
        None,
        &ripht_log,
    )?;
    ripht.release_on_terminate(fixture.finish_on_release.clone());
    wait_tcp_ready(args.ripht_port, &cancelled)?;

    check_cancelled(&cancelled)?;
    validate_nginx_container(&args.nginx_image, &proof_root, &cancelled)?;
    check_cancelled(&cancelled)?;
    let mut nginx =
        create_nginx_container(&args.nginx_image, &proof_root, args.nginx_port, &cancelled)?;
    nginx.start(&cancelled)?;
    if let Err(error) = wait_tcp_ready(args.nginx_port, &cancelled) {
        print_log("Ripht", &ripht_log);
        print_log("nginx", &temp.path().join("nginx-error.log"));
        return Err(error);
    }

    ripht.release_on_terminate(fixture.finish_on_release.clone());
    let proof_result = prove_finish_through_nginx(
        "on",
        args.nginx_port,
        args.hold_ms,
        &fixture.finish_on_started,
        &fixture.finish_on_release,
        &fixture.finish_on_completed,
        &report_file,
        &nginx_log,
        temp.path(),
        &cancelled,
    );
    if let Err(error) = proof_result {
        print_log("Ripht", &ripht_log);
        print_log("nginx", &temp.path().join("nginx-error.log"));
        return Err(error);
    }
    ripht.release_on_terminate(fixture.finish_off_release.clone());
    let proof_result = (|| -> DynResult<()> {
        prove_finish_through_nginx(
            "off",
            args.nginx_port,
            args.hold_ms,
            &fixture.finish_off_started,
            &fixture.finish_off_release,
            &fixture.finish_off_completed,
            &report_file,
            &nginx_log,
            temp.path(),
            &cancelled,
        )?;
        prove_request_buffering(
            args.nginx_port,
            &fixture.upload_dispatched,
            &report_file,
            temp.path(),
            &cancelled,
        )?;
        prove_response_spill(args.nginx_port, &report_file, temp.path(), &cancelled)?;
        prove_downstream_abort(args.nginx_port, &report_file, temp.path(), &cancelled)?;
        Ok(())
    })();
    if let Err(error) = proof_result {
        print_log("Ripht", &ripht_log);
        print_log("nginx", &temp.path().join("nginx-error.log"));
        return Err(error);
    }

    nginx.remove()?;
    ripht.terminate()?;
    println!(
        "nginx-proxy proved response buffering on/off, request and response temp files, and downstream abort propagation"
    );
    Ok(())
}

fn validate_ports_named(
    first: u16,
    second: u16,
    first_name: &str,
    second_name: &str,
) -> DynResult<()> {
    if first == second {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{first_name} and {second_name} ports must differ"),
        )
        .into());
    }
    for (address, port) in proof_bind_addresses(first, second) {
        TcpListener::bind((address, port)).map_err(|error| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{address}:{port} is unavailable: {error}"),
            )
        })?;
    }
    Ok(())
}

fn proof_bind_addresses(ripht_port: u16, nginx_port: u16) -> [(&'static str, u16); 2] {
    [("0.0.0.0", ripht_port), ("127.0.0.1", nginx_port)]
}

fn require_docker_20_10(cancelled: &AtomicBool) -> DynResult<()> {
    let mut command = Command::new("docker");
    command.args(["version", "--format", "{{.Server.Version}}"]);
    let output = run_command_capture(&mut command, cancelled, "Docker daemon version check")
        .map_err(|error| io::Error::other(format!("Docker is required: {error}")))?;
    require_output_success("Docker daemon version check", &output)?;
    let version = String::from_utf8(output.stdout)?;
    let mut numbers = version.trim().split('.');
    let major = numbers.next().and_then(|value| value.parse::<u64>().ok());
    let minor = numbers.next().and_then(|value| value.parse::<u64>().ok());
    if !matches!((major, minor), (Some(major), Some(minor)) if (major, minor) >= (20, 10)) {
        return Err(io::Error::other(format!(
            "Docker Engine 20.10 or newer is required, observed `{}`",
            version.trim()
        ))
        .into());
    }
    Ok(())
}

fn validate_nginx_image(image: &str) -> DynResult<()> {
    let Some((name, digest)) = image.rsplit_once("@sha256:") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--nginx-image must be pinned by sha256 digest",
        )
        .into());
    };
    if name.is_empty()
        || digest.len() != 64
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        || image.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "invalid pinned nginx image").into(),
        );
    }
    Ok(())
}

fn validate_container_id(id: &str) -> DynResult<()> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("docker create returned an invalid container ID").into());
    }
    Ok(())
}

fn nginx_container_arguments(image: &str, proof_root: &Path) -> DynResult<Vec<String>> {
    let root = proof_root.to_str().ok_or("proof root is not UTF-8")?;
    Ok(vec![
        "--add-host".to_owned(),
        "host.docker.internal:host-gateway".to_owned(),
        "--mount".to_owned(),
        format!("type=bind,src={root},dst=/proof"),
        "--entrypoint".to_owned(),
        "nginx".to_owned(),
        image.to_owned(),
    ])
}

fn validate_nginx_container(
    image: &str,
    proof_root: &Path,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let mut arguments = nginx_container_arguments(image, proof_root)?;
    arguments.extend(["-t", "-c", "/proof/nginx.conf"].map(str::to_owned));
    let mut container = ContainerGuard::create(&arguments, cancelled)?;
    let output = container.start_attached(cancelled)?;
    require_output_success("nginx configuration validation", &output)?;
    container.remove()?;
    Ok(())
}

fn create_nginx_container(
    image: &str,
    proof_root: &Path,
    nginx_port: u16,
    cancelled: &AtomicBool,
) -> DynResult<ContainerGuard> {
    let mut arguments = vec![
        "--publish".to_owned(),
        format!("127.0.0.1:{nginx_port}:8080"),
    ];
    arguments.extend(nginx_container_arguments(image, proof_root)?);
    arguments.extend(["-c", "/proof/nginx.conf", "-g", "daemon off;"].map(str::to_owned));
    ContainerGuard::create(&arguments, cancelled)
}

fn render_nginx_config() -> String {
    String::from(
        r#"pid /proof/nginx.pid;
error_log /proof/nginx-error.log notice;
events { worker_connections 128; }
http {
    access_log /proof/nginx-access.log combined;
    client_body_temp_path /proof/client-temp 1 2;
    proxy_temp_path /proof/proxy-temp 1 2;
    server {
        listen 8080;
        client_max_body_size 32m;

        location /finish-on { proxy_buffering on; include /proof/proxy.conf; }
        location /probe-on { proxy_buffering on; include /proof/proxy.conf; }
        location /finish-off { proxy_buffering off; include /proof/proxy.conf; }
        location /probe-off { proxy_buffering off; include /proof/proxy.conf; }
        location /upload {
            client_body_buffer_size 1k;
            proxy_request_buffering on;
            include /proof/proxy.conf;
        }
        location /large {
            proxy_buffering on;
            proxy_buffer_size 1k;
            proxy_buffers 2 1k;
            proxy_busy_buffers_size 1k;
            proxy_max_temp_file_size 32m;
            proxy_temp_file_write_size 1k;
            include /proof/proxy.conf;
        }
        location /sse {
            proxy_buffering off;
            proxy_ignore_client_abort off;
            include /proof/proxy.conf;
        }
        location /follow-up { proxy_buffering off; include /proof/proxy.conf; }
    }
}
"#,
    )
}

fn render_proxy_config(ripht_port: u16) -> String {
    format!(
        r#"proxy_http_version 1.1;
proxy_set_header Connection "";
proxy_set_header Host $host;
proxy_cache off;
proxy_ignore_headers X-Accel-Buffering;
proxy_pass http://host.docker.internal:{ripht_port};
"#
    )
}

fn write_proxy_fixture(temp: &Path, hold_ms: u64) -> DynResult<ProxyFixture> {
    let app_root = temp.join("nginx-app");
    let public = app_root.join("public");
    fs::create_dir_all(&public)?;
    let finish_on_started = temp.join("finish-on.started");
    let finish_on_release = temp.join("finish-on.release");
    let finish_on_completed = temp.join("finish-on.completed");
    let finish_off_started = temp.join("finish-off.started");
    let finish_off_release = temp.join("finish-off.release");
    let finish_off_completed = temp.join("finish-off.completed");
    let upload_dispatched = temp.join("upload.dispatched");
    let deadline_ns = hold_ms
        .checked_add(5_000)
        .and_then(|value| value.checked_mul(1_000_000))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "hold-ms deadline overflow"))?;
    let script = format!(
        r#"<?php
$path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
if ($path === '/probe-on' || $path === '/probe-off' || $path === '/follow-up') {{
    header('Content-Type: text/plain');
    echo $path === '/follow-up' ? 'follow-up' : 'probe';
    return;
}}
if ($path === '/upload') {{
    $body = file_get_contents('php://input');
    file_put_contents({upload_dispatched}, 'dispatched');
    header('Content-Type: text/plain');
    echo $body;
    return;
}}
if ($path === '/large') {{
    header('Content-Type: application/octet-stream');
    for ($i = 0; $i < 256; $i++) {{
        echo str_repeat('R', 65536);
    }}
    return;
}}
if ($path === '/sse') {{
    header('Content-Type: text/event-stream');
    echo "data: first\n\n";
    flush();
    for ($i = 0; $i < 512; $i++) {{
        usleep(2_000);
        echo 'data: ' . str_repeat('S', 65536) . "\n\n";
        flush();
    }}
    return;
}}
$finish = match ($path) {{
    '/finish-on' => [{on_started}, {on_release}, {on_completed}],
    '/finish-off' => [{off_started}, {off_release}, {off_completed}],
    default => null,
}};
if ($finish === null) {{
    http_response_code(404);
    return;
}}
header('Content-Type: text/plain');
header('X-Finish-Phase: before');
echo 'before';
fastcgi_finish_request();
file_put_contents($finish[0], 'started');
$deadline = hrtime(true) + {deadline_ns};
while (!is_file($finish[1])) {{
    if (hrtime(true) >= $deadline) {{
        throw new RuntimeException('nginx-proxy release timed out');
    }}
    usleep(1_000);
}}
file_put_contents($finish[2], 'completed');
header('X-Finish-Phase: after');
echo 'after';
"#,
        upload_dispatched = php_string(&upload_dispatched)?,
        on_started = php_string(&finish_on_started)?,
        on_release = php_string(&finish_on_release)?,
        on_completed = php_string(&finish_on_completed)?,
        off_started = php_string(&finish_off_started)?,
        off_release = php_string(&finish_off_release)?,
        off_completed = php_string(&finish_off_completed)?,
        deadline_ns = deadline_ns,
    );
    fs::write(public.join("index.php"), script)?;

    Ok(ProxyFixture {
        app_root,
        finish_on_started,
        finish_on_release,
        finish_on_completed,
        finish_off_started,
        finish_off_release,
        finish_off_completed,
        upload_dispatched,
    })
}

#[allow(clippy::too_many_arguments)]
fn prove_finish_through_nginx(
    mode: &str,
    nginx_port: u16,
    hold_ms: u64,
    started: &Path,
    release: &Path,
    completed: &Path,
    report_file: &Path,
    access_log: &Path,
    temp: &Path,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let report_snapshot = fs::read(report_file)?;
    let before = read_report_file_strict(report_file)?.len();
    let body = temp.join(format!("finish-{mode}.body"));
    let headers = temp.join(format!("finish-{mode}.headers"));
    let mut finish = spawn_curl(
        &format!("http://127.0.0.1:{nginx_port}/finish-{mode}"),
        &body,
        Some(&headers),
    )?;
    require_success(
        &format!("nginx proxy_buffering {mode} early-finish request"),
        &finish.wait_interruptible(cancelled)?,
    )?;
    validate_finished_response(&body, &headers)?;
    wait_for_path(started, "nginx continuation-start marker", cancelled)?;
    wait_for_log_entry(access_log, &format!("/finish-{mode}"), cancelled)?;
    require_absent(completed, "nginx continuation-complete marker")?;
    require_report_bytes_unchanged(report_file, &report_snapshot)?;

    let probe_body = temp.join(format!("probe-{mode}.body"));
    let mut probe = spawn_curl(
        &format!("http://127.0.0.1:{nginx_port}/probe-{mode}"),
        &probe_body,
        None,
    )?;
    wait_observation_window(Duration::from_millis(hold_ms), cancelled)?;
    if probe.try_wait()?.is_some() {
        return Err(io::Error::other(format!(
            "proxy_buffering {mode} probe completed while PHP held the worker"
        ))
        .into());
    }

    fs::write(release, b"release")?;
    wait_for_path(completed, "nginx continuation-complete marker", cancelled)?;
    wait_for_report_count(report_file, before + 1, cancelled)?;
    require_success("nginx queued probe", &probe.wait_interruptible(cancelled)?)?;
    if fs::read(&probe_body)? != b"probe" {
        return Err(io::Error::other("nginx queued probe returned an unexpected body").into());
    }
    wait_for_report_count(report_file, before + 2, cancelled)?;
    let frames = read_response_frames_strict(report_file)?;
    require_exact_report_total(&frames, before + 2)?;
    validate_report_pair(&frames[before..before + 2])?;
    Ok(())
}

fn require_report_bytes_unchanged(path: &Path, snapshot: &[u8]) -> DynResult<()> {
    if fs::read(path)? == snapshot {
        Ok(())
    } else {
        Err(io::Error::other("report file bytes changed before continuation release").into())
    }
}

fn require_exact_report_total(frames: &[WorkerResponseFrame], expected: usize) -> DynResult<()> {
    if frames.len() == expected {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "expected exactly {expected} terminal reports, observed {}",
            frames.len()
        ))
        .into())
    }
}

fn wait_for_log_entry(path: &Path, entry: &str, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if fs::read_to_string(path).is_ok_and(|contents| contents.contains(entry)) {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("nginx access log did not record {entry}"),
    )
    .into())
}

fn has_proxy_temp_warning(contents: &str) -> bool {
    contents.contains("buffered to a temporary file /proof/proxy-temp/")
}

fn has_client_temp_warning(contents: &str) -> bool {
    contents.contains("client request body is buffered to a temporary file /proof/client-temp/")
}

fn wait_for_report_count(path: &Path, expected: usize, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if read_response_frames(path)?.len() >= expected {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("terminal report count did not reach {expected}"),
    )
    .into())
}

fn prove_request_buffering(
    nginx_port: u16,
    dispatched: &Path,
    report_file: &Path,
    temp: &Path,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let report_snapshot = fs::read(report_file)?;
    let before = read_report_file_strict(report_file)?.len();
    let body_size = 64 * 1024;
    let first_size = 48 * 1024;
    let mut request_body = vec![b'A'; first_size];
    request_body.extend(vec![b'Z'; body_size - first_size]);
    let mut stream = TcpStream::connect(("127.0.0.1", nginx_port))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    write!(
        stream,
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {body_size}\r\nConnection: close\r\n\r\n"
    )?;
    stream.write_all(&request_body[..first_size])?;
    stream.flush()?;
    wait_for_client_temp_warning(&temp.join("nginx-error.log"), cancelled)?;
    require_absent(dispatched, "PHP upload dispatch marker")?;
    require_report_bytes_unchanged(report_file, &report_snapshot)?;

    stream.write_all(&request_body[first_size..])?;
    let response = read_http_response(stream)
        .map_err(|error| io::Error::other(format!("request buffering response failed: {error}")))?;
    if response != request_body {
        return Err(io::Error::other("buffered upload did not preserve its body").into());
    }
    wait_for_path(dispatched, "PHP upload dispatch marker", cancelled)?;
    wait_for_report_count(report_file, before + 1, cancelled)?;
    let frames = read_response_frames_strict(report_file)?;
    require_exact_report_total(&frames, before + 1)?;
    validate_probe_report(&frames[before])?;
    wait_for_tree_empty(
        &temp.join("client-temp"),
        "nginx request temp files",
        cancelled,
    )?;
    Ok(())
}

fn prove_response_spill(
    nginx_port: u16,
    report_file: &Path,
    temp: &Path,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let before = read_report_file_strict(report_file)?.len();
    let mut stream = TcpStream::connect(("127.0.0.1", nginx_port))?;
    SockRef::from(&stream).set_recv_buffer_size(32 * 1024)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    stream.flush()?;
    wait_for_proxy_temp_warning(&temp.join("nginx-error.log"), cancelled)?;
    let response = read_http_response(stream)
        .map_err(|error| io::Error::other(format!("response spill response failed: {error}")))?;
    if response.len() != 16 * 1024 * 1024 || response.iter().any(|byte| *byte != b'R') {
        return Err(io::Error::other("spilled nginx response was not byte-exact").into());
    }
    wait_for_report_count(report_file, before + 1, cancelled)?;
    let frames = read_response_frames_strict(report_file)?;
    require_exact_report_total(&frames, before + 1)?;
    validate_probe_report(&frames[before])?;
    wait_for_tree_empty(
        &temp.join("proxy-temp"),
        "nginx response temp files",
        cancelled,
    )?;
    Ok(())
}

fn wait_for_proxy_temp_warning(path: &Path, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if fs::read_to_string(path).is_ok_and(|contents| has_proxy_temp_warning(&contents)) {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "nginx did not report its configured response temp path",
    )
    .into())
}

fn wait_for_client_temp_warning(path: &Path, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if fs::read_to_string(path).is_ok_and(|contents| has_client_temp_warning(&contents)) {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "nginx did not report its configured request temp path",
    )
    .into())
}

fn prove_downstream_abort(
    nginx_port: u16,
    report_file: &Path,
    temp: &Path,
    cancelled: &AtomicBool,
) -> DynResult<()> {
    let before = read_report_file_strict(report_file)?.len();
    let mut stream = TcpStream::connect(("127.0.0.1", nginx_port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut reader = BufReader::new(stream);
    let mut observed = Vec::new();
    while !observed
        .windows(b"data: first\n\n".len())
        .any(|window| window == b"data: first\n\n")
    {
        observed.push(reader.read_u8()?);
        if observed.len() > 64 * 1024 {
            return Err(io::Error::other("SSE first event was not observed").into());
        }
    }
    drop(reader);
    wait_for_report_count(report_file, before + 1, cancelled)?;
    let frames = read_response_frames(report_file)?;
    validate_client_closed_report(&frames[before])?;

    let body = temp.join("follow-up.body");
    let mut follow_up = spawn_curl(
        &format!("http://127.0.0.1:{nginx_port}/follow-up"),
        &body,
        None,
    )?;
    require_success(
        "post-abort follow-up",
        &follow_up.wait_interruptible(cancelled)?,
    )?;
    if fs::read(body)? != b"follow-up" {
        return Err(io::Error::other("post-abort follow-up returned an unexpected body").into());
    }
    wait_for_report_count(report_file, before + 2, cancelled)?;
    let frames = read_response_frames_strict(report_file)?;
    require_exact_report_total(&frames, before + 2)?;
    validate_probe_report(&frames[before + 1])?;
    if frames[before].request_id() == frames[before + 1].request_id() {
        return Err(io::Error::other("post-abort follow-up reused a request ID").into());
    }
    if frames[before].identity() != frames[before + 1].identity() {
        return Err(io::Error::other("worker was not reusable after downstream abort").into());
    }
    Ok(())
}

fn validate_client_closed_report(frame: &WorkerResponseFrame) -> DynResult<()> {
    let WorkerResponseFrame::RequestDone {
        report, shutdown, ..
    } = frame
    else {
        return Err(io::Error::other("abort report was not terminal").into());
    };
    if report.status_code != 200
        || report.exit_status != 0
        || !report.php_success
        || report.finalized_early
        || report.aborted
        || !report.client_closed
        || report.timed_out
        || report.post_finish_duration_ns.is_some()
        || report.abort_reason.is_some()
        || shutdown.is_some()
    {
        return Err(io::Error::other(format!(
            "downstream abort report was inconsistent: {report:?}"
        ))
        .into());
    }
    Ok(())
}

fn wait_for_tree_empty(root: &Path, name: &str, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if !tree_has_file(root)? {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, format!("{name} were not removed")).into())
}

fn tree_has_file(root: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_file() || path.is_dir() && tree_has_file(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_http_response(mut stream: TcpStream) -> DynResult<Vec<u8>> {
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let delimiter = b"\r\n\r\n";
    let offset = response
        .windows(delimiter.len())
        .position(|window| window == delimiter)
        .ok_or_else(|| io::Error::other("HTTP response had no header terminator"))?;
    let headers = &response[..offset];
    if !headers.starts_with(b"HTTP/1.1 200") {
        return Err(io::Error::other("HTTP response was not 200").into());
    }
    let body = &response[offset + delimiter.len()..];
    if String::from_utf8_lossy(headers)
        .lines()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
    {
        decode_chunked(body)
    } else {
        Ok(body.to_vec())
    }
}

fn decode_chunked(mut bytes: &[u8]) -> DynResult<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = bytes
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| io::Error::other("invalid chunk header"))?;
        let size = usize::from_str_radix(
            std::str::from_utf8(&bytes[..line_end])?
                .split(';')
                .next()
                .expect("split always yields one field"),
            16,
        )?;
        bytes = &bytes[line_end + 2..];
        if size == 0 {
            return Ok(body);
        }
        if bytes.len() < size + 2 || &bytes[size..size + 2] != b"\r\n" {
            return Err(io::Error::other("invalid chunk body").into());
        }
        body.extend_from_slice(&bytes[..size]);
        bytes = &bytes[size + 2..];
    }
}

trait ReadByte {
    fn read_u8(&mut self) -> io::Result<u8>;
}

impl<T: Read> ReadByte for T {
    fn read_u8(&mut self) -> io::Result<u8> {
        let mut byte = [0];
        self.read_exact(&mut byte)?;
        Ok(byte[0])
    }
}

fn cancellation_flag() -> DynResult<Arc<AtomicBool>> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancelled);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))?;
    Ok(cancelled)
}

fn run_sink_http_latency(args: SinkHttpLatency) -> DynResult<()> {
    validate_ports(args.ripht_port, args.php_port)?;
    for prerequisite in ["php", "curl", "oha"] {
        require_command(prerequisite)?;
    }

    let cancelled = cancellation_flag()?;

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

fn parse_proxy_hold_ms(value: &str) -> Result<u64, String> {
    let value = parse_nonzero_u64(value)?;
    (value <= 60_000)
        .then_some(value)
        .ok_or_else(|| "hold-ms must not exceed 60000".to_owned())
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

fn validate_port(port: u16) -> DynResult<()> {
    TcpListener::bind(("127.0.0.1", port))
        .map(|_| ())
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("port {port} is unavailable: {error}"),
            )
            .into()
        })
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

struct FinishFixture {
    app_root: PathBuf,
    started: PathBuf,
    release: PathBuf,
    completed: PathBuf,
}

fn write_finish_fixture(temp: &Path) -> DynResult<FinishFixture> {
    let app_root = temp.join("finish-app");
    let public = app_root.join("public");
    fs::create_dir_all(&public)?;
    let started = temp.join("continuation.started");
    let release = temp.join("continuation.release");
    let completed = temp.join("continuation.completed");
    let script = format!(
        r#"<?php
$path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
if ($path === '/probe') {{
    header('Content-Type: text/plain');
    echo 'probe';
    return;
}}
if ($path !== '/finish') {{
    http_response_code(404);
    return;
}}
header('Content-Type: text/plain');
header('X-Finish-Phase: before');
echo 'before';
fastcgi_finish_request();
file_put_contents({started}, 'started');
$deadline = hrtime(true) + 15_000_000_000;
while (!is_file({release})) {{
    if (hrtime(true) >= $deadline) {{
        throw new RuntimeException('finish-http release timed out');
    }}
    usleep(1_000);
}}
file_put_contents({completed}, 'completed');
header('X-Finish-Phase: after');
echo 'after';
"#,
        started = php_string(&started)?,
        release = php_string(&release)?,
        completed = php_string(&completed)?,
    );
    fs::write(public.join("index.php"), script)?;
    Ok(FinishFixture {
        app_root,
        started,
        release,
        completed,
    })
}

fn php_string(path: &Path) -> DynResult<String> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "fixture path is not UTF-8"))?;
    Ok(format!(
        "'{}'",
        path.replace('\\', "\\\\").replace('\'', "\\'")
    ))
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

fn spawn_curl(url: &str, body: &Path, headers: Option<&Path>) -> DynResult<ChildGuard> {
    let mut command = Command::new("curl");
    command
        .args(["--fail", "--silent", "--show-error", "--output"])
        .arg(body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(headers) = headers {
        command.args(["--dump-header"]).arg(headers);
    }
    command.arg(url);
    Ok(ChildGuard::spawn(&mut command)?)
}

fn wait_tcp_ready(port: u16, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("server did not listen on 127.0.0.1:{port}"),
    )
    .into())
}

fn wait_for_path(path: &Path, name: &str, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if path.is_file() {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, format!("{name} was not created")).into())
}

fn require_absent(path: &Path, name: &str) -> DynResult<()> {
    if path.exists() {
        Err(io::Error::other(format!("{name} appeared before continuation release")).into())
    } else {
        Ok(())
    }
}

fn validate_finished_response(body: &Path, headers: &Path) -> DynResult<()> {
    if fs::read(body)? != b"before" {
        return Err(io::Error::other("early response body was not exactly `before`").into());
    }
    let headers = fs::read_to_string(headers)?;
    let mut before = false;
    for line in headers.lines() {
        if line.eq_ignore_ascii_case("x-finish-phase: before") {
            before = true;
        }
        if line.eq_ignore_ascii_case("x-finish-phase: after") {
            return Err(io::Error::other("late response header reached the client").into());
        }
    }
    if !before {
        return Err(io::Error::other("early response header was absent").into());
    }
    Ok(())
}

fn read_response_frames(path: &Path) -> DynResult<Vec<WorkerResponseFrame>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    fs::read(path)?
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.ends_with(b"\n") && line.len() > 1)
        .map(|line| serde_json::from_slice(&line[..line.len() - 1]).map_err(Into::into))
        .collect()
}

fn read_response_frames_strict(path: &Path) -> DynResult<Vec<WorkerResponseFrame>> {
    let bytes = fs::read(path)?;
    let Some(records) = bytes.strip_suffix(b"\n") else {
        return Err(io::Error::other("report file is empty or not newline-terminated").into());
    };
    records
        .split(|byte| *byte == b'\n')
        .map(|record| {
            if record.is_empty() {
                Err(io::Error::other("report file contains an empty record").into())
            } else {
                serde_json::from_slice(record).map_err(Into::into)
            }
        })
        .collect()
}

fn read_report_file_strict(path: &Path) -> DynResult<Vec<WorkerResponseFrame>> {
    if fs::read(path)?.is_empty() {
        Ok(Vec::new())
    } else {
        read_response_frames_strict(path)
    }
}

fn require_no_report(path: &Path) -> DynResult<()> {
    if fs::read(path)?.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other("report bytes appeared before continuation release").into())
    }
}

fn wait_for_early_report(path: &Path, cancelled: &AtomicBool) -> DynResult<WorkerResponseFrame> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        if let Some(frame) = read_response_frames(path)?.into_iter().find(|frame| {
            matches!(
                frame,
                WorkerResponseFrame::RequestDone { report, .. } if report.finalized_early
            )
        }) {
            return Ok(frame);
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "early-finish RequestDone report was not emitted",
    )
    .into())
}

fn validate_early_report(frame: &WorkerResponseFrame) -> DynResult<()> {
    let WorkerResponseFrame::RequestDone {
        report, shutdown, ..
    } = frame
    else {
        return Err(io::Error::other("report file contained a non-terminal frame").into());
    };
    if report.status_code != 200
        || report.exit_status != 0
        || !report.php_success
        || !report.finalized_early
        || report.aborted
        || report.client_closed
        || report.timed_out
        || report.abort_reason.is_some()
        || report
            .post_finish_duration_ns
            .is_none_or(|duration| duration == 0)
        || shutdown.is_some()
    {
        return Err(io::Error::other(format!(
            "early-finish RequestDone report was inconsistent: {report:?}"
        ))
        .into());
    }
    Ok(())
}

fn wait_for_report_pair(path: &Path, cancelled: &AtomicBool) -> DynResult<()> {
    for _ in 0..READINESS_ATTEMPTS {
        check_cancelled(cancelled)?;
        let frames = read_response_frames(path)?;
        if frames.len() >= 2 {
            return Ok(());
        }
        thread::sleep(READINESS_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "both RequestDone reports were not emitted",
    )
    .into())
}

fn validate_report_pair(frames: &[WorkerResponseFrame]) -> DynResult<()> {
    let [early, probe] = frames else {
        return Err(io::Error::other(format!(
            "expected exactly two RequestDone reports, observed {}",
            frames.len()
        ))
        .into());
    };

    validate_early_report(early)?;
    validate_probe_report(probe)?;
    if early.request_id() == probe.request_id() {
        return Err(io::Error::other("early and probe reports reused a request ID").into());
    }
    if early.identity() != probe.identity() {
        return Err(io::Error::other("probe did not reuse the early request worker").into());
    }
    Ok(())
}

fn validate_probe_report(frame: &WorkerResponseFrame) -> DynResult<()> {
    let WorkerResponseFrame::RequestDone {
        report, shutdown, ..
    } = frame
    else {
        return Err(io::Error::other("report file contained a non-terminal frame").into());
    };
    if report.status_code != 200
        || report.exit_status != 0
        || !report.php_success
        || report.finalized_early
        || report.aborted
        || report.client_closed
        || report.timed_out
        || report.abort_reason.is_some()
        || report.post_finish_duration_ns.is_some()
        || shutdown.is_some()
    {
        return Err(io::Error::other(format!(
            "probe RequestDone report was inconsistent: {report:?}"
        ))
        .into());
    }
    Ok(())
}

fn wait_observation_window(duration: Duration, cancelled: &AtomicBool) -> DynResult<()> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        check_cancelled(cancelled)?;
        thread::sleep(
            Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    Ok(())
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
    use std::{
        env,
        io::Write as _,
        num::{NonZeroU32, NonZeroU64},
        process::Command,
        sync::atomic::AtomicBool,
        time::Duration,
    };

    use clap::Parser;
    use ripht_server::{ShutdownRelay, WorkerAbortReason, WorkerExecutionReport, WorkerIdentity};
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
        let Task::SinkHttpLatency(args) = cli.command else {
            panic!("unexpected task");
        };
        assert_eq!(args.requests, DEFAULT_REQUESTS);
        assert_eq!(args.ripht_port, DEFAULT_RIPHT_PORT);
        assert_eq!(args.php_port, DEFAULT_PHP_PORT);
        assert!(args.binary.is_none());
    }

    #[test]
    fn finish_cli_defaults_are_stable() {
        let cli = Cli::try_parse_from(["xtask", "finish-http"]).unwrap();
        let Task::FinishHttp(args) = cli.command else {
            panic!("unexpected task");
        };
        assert_eq!(args.ripht_port, DEFAULT_FINISH_PORT);
        assert_eq!(args.hold_ms, DEFAULT_HOLD_MS);
        assert!(args.binary.is_none());
    }

    #[test]
    fn nginx_proxy_cli_defaults_are_stable() {
        let cli = Cli::try_parse_from(["xtask", "nginx-proxy"]).unwrap();
        let Task::NginxProxy(args) = cli.command else {
            panic!("unexpected task");
        };
        assert_eq!(args.ripht_port, DEFAULT_NGINX_RIPHT_PORT);
        assert_eq!(args.nginx_port, DEFAULT_NGINX_PORT);
        assert_eq!(args.hold_ms, DEFAULT_HOLD_MS);
        assert_eq!(args.nginx_image, DEFAULT_NGINX_IMAGE);
        assert!(args.binary.is_none());
    }

    #[test]
    fn nginx_proxy_cli_rejects_zero_values_and_equal_ports() {
        for arguments in [
            ["xtask", "nginx-proxy", "--ripht-port", "0"],
            ["xtask", "nginx-proxy", "--nginx-port", "0"],
            ["xtask", "nginx-proxy", "--hold-ms", "0"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
        assert!(validate_ports_named(19_090, 19_090, "Ripht", "nginx").is_err());
    }

    #[test]
    fn nginx_image_and_container_ids_are_strictly_validated() {
        assert!(validate_nginx_image(DEFAULT_NGINX_IMAGE).is_ok());
        assert!(validate_nginx_image("nginx:latest").is_err());
        assert!(validate_nginx_image("nginx@sha256:abc").is_err());
        assert!(validate_nginx_image(&format!("nginx@sha256:{} ", "a".repeat(64))).is_err());

        assert!(validate_container_id(&"a".repeat(64)).is_ok());
        assert!(validate_container_id(&"a".repeat(63)).is_err());
        assert!(validate_container_id(&format!("{}g", "a".repeat(63))).is_err());
    }

    #[test]
    fn nginx_config_pins_the_proof_boundaries() {
        let config = render_nginx_config();
        let proxy = render_proxy_config(DEFAULT_NGINX_RIPHT_PORT);
        assert!(config.contains("listen 8080;"));
        assert!(config.contains("proxy_buffering on"));
        assert!(config.contains("proxy_buffering off"));
        assert!(!config.contains("client_body_in_file_only"));
        assert!(config.contains("proxy_ignore_client_abort off"));
        assert!(proxy.contains("proxy_http_version 1.1"));
        assert!(proxy.contains("proxy_set_header Connection \"\""));
        assert!(proxy.contains("proxy_ignore_headers X-Accel-Buffering"));
        assert!(proxy.contains(&format!(
            "proxy_pass http://host.docker.internal:{DEFAULT_NGINX_RIPHT_PORT}"
        )));
    }

    #[test]
    fn nginx_common_arguments_include_host_gateway_for_every_container() {
        let temp = tempfile::tempdir().unwrap();
        let arguments = nginx_container_arguments(DEFAULT_NGINX_IMAGE, temp.path()).unwrap();
        assert!(
            arguments
                .windows(2)
                .any(|pair| { pair == ["--add-host", "host.docker.internal:host-gateway"] })
        );
        assert!(arguments.windows(2).any(|pair| pair[0] == "--mount"));
    }

    #[test]
    fn proof_port_validation_matches_runtime_bind_addresses() {
        assert_eq!(
            proof_bind_addresses(19_090, 19_091),
            [("0.0.0.0", 19_090), ("127.0.0.1", 19_091)]
        );
    }

    #[test]
    fn proxy_hold_is_bounded_for_the_fixture_deadline() {
        assert_eq!(parse_proxy_hold_ms("1").unwrap(), 1);
        assert_eq!(parse_proxy_hold_ms("60000").unwrap(), 60_000);
        assert!(parse_proxy_hold_ms("60001").is_err());
    }

    #[test]
    fn report_snapshot_preserves_complete_records_and_partial_tail() {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{}\n{{\"kind\":", request_done_json()).unwrap();
        let snapshot = fs::read(file.path()).unwrap();
        assert!(require_report_bytes_unchanged(file.path(), &snapshot).is_ok());
        write!(file, "changed").unwrap();
        assert!(require_report_bytes_unchanged(file.path(), &snapshot).is_err());
    }

    #[test]
    fn exact_report_total_rejects_extra_frames() {
        let frames = vec![
            request_done(7, 1, 123, true, None),
            request_done(8, 1, 123, false, None),
        ];
        assert!(require_exact_report_total(&frames, 2).is_ok());
        assert!(require_exact_report_total(&frames, 1).is_err());
    }

    #[test]
    fn client_closed_report_requires_the_exact_terminal_state() {
        assert!(validate_client_closed_report(&client_closed_report(|_| {})).is_ok());
        let failures = [
            client_closed_report(|report| report.status_code = 500),
            client_closed_report(|report| report.exit_status = 1),
            client_closed_report(|report| report.php_success = false),
            client_closed_report(|report| report.finalized_early = true),
            client_closed_report(|report| report.aborted = true),
            client_closed_report(|report| report.client_closed = false),
            client_closed_report(|report| report.timed_out = true),
            client_closed_report(|report| report.post_finish_duration_ns = Some(1)),
            client_closed_report(|report| report.abort_reason = Some(WorkerAbortReason::HostAbort)),
            client_closed_report(|report| {
                report.abort_reason = Some(WorkerAbortReason::ClientClosed)
            }),
        ];
        for frame in failures {
            assert!(validate_client_closed_report(&frame).is_err());
        }
    }

    #[test]
    fn temp_tree_detection_recurses_and_log_match_is_exact() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("1/02");
        fs::create_dir_all(&nested).unwrap();
        assert!(!tree_has_file(temp.path()).unwrap());
        fs::write(nested.join("temp"), b"x").unwrap();
        assert!(tree_has_file(temp.path()).unwrap());
        assert!(has_proxy_temp_warning(
            "upstream response is buffered to a temporary file /proof/proxy-temp/1/00/file"
        ));
        assert!(!has_proxy_temp_warning(
            "upstream response used /tmp/proxy-temp/file"
        ));
        assert!(has_client_temp_warning(
            "a client request body is buffered to a temporary file /proof/client-temp/1/00/file"
        ));
        assert!(!has_client_temp_warning(
            "a client request body used /tmp/client-temp/file"
        ));
    }

    #[test]
    fn failed_container_removal_retains_the_exact_locator_for_retry() {
        let locator = "a".repeat(64);
        let mut guard = ContainerGuard {
            locator: Some(locator.clone()),
        };
        let failure = Command::new("false").status().unwrap();
        assert!(guard.record_removal(failure).is_err());
        assert_eq!(guard.locator.as_deref(), Some(locator.as_str()));
        let success = Command::new("true").status().unwrap();
        guard.record_removal(success).unwrap();
        assert!(guard.locator.is_none());
    }

    #[test]
    fn chunked_response_decoder_is_strict() {
        assert_eq!(
            decode_chunked(b"6\r\nbefore\r\n0\r\n\r\n").unwrap(),
            b"before"
        );
        assert!(decode_chunked(b"5\r\nbef").is_err());
        assert!(decode_chunked(b"nope\r\n").is_err());
    }

    #[test]
    fn finish_cli_rejects_zero_values() {
        for arguments in [
            ["xtask", "finish-http", "--ripht-port", "0"],
            ["xtask", "finish-http", "--hold-ms", "0"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn finish_fixture_uses_release_gated_markers() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = write_finish_fixture(temp.path()).unwrap();
        let script = fs::read_to_string(fixture.app_root.join("public/index.php")).unwrap();
        let finish = script.find("fastcgi_finish_request()").unwrap();
        let started = script.find("continuation.started").unwrap();
        let release = script.find("continuation.release").unwrap();
        let completed = script.find("continuation.completed").unwrap();
        assert!(finish < started && started < release && release < completed);
        assert!(script.contains("header('X-Finish-Phase: after')"));
        assert!(script.contains("echo 'after'"));
    }

    #[test]
    fn finished_response_rejects_late_projection() {
        let temp = tempfile::tempdir().unwrap();
        let body = temp.path().join("body");
        let headers = temp.path().join("headers");
        fs::write(&body, b"before").unwrap();
        fs::write(&headers, b"HTTP/1.1 200 OK\r\nX-Finish-Phase: before\r\n").unwrap();
        assert!(validate_finished_response(&body, &headers).is_ok());
        fs::write(&body, b"beforeafter").unwrap();
        assert!(validate_finished_response(&body, &headers).is_err());
        fs::write(&body, b"before").unwrap();
        fs::write(
            &headers,
            b"X-Finish-Phase: before\r\nX-Finish-Phase: after\r\n",
        )
        .unwrap();
        assert!(validate_finished_response(&body, &headers).is_err());
    }

    #[test]
    fn typed_request_done_report_is_validated() {
        let frame: WorkerResponseFrame = serde_json::from_str(request_done_json()).unwrap();
        assert!(validate_early_report(&frame).is_ok());
    }

    #[test]
    fn report_reader_retries_an_unterminated_tail() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "{}", request_done_json()).unwrap();
        write!(file, "{{\"kind\":\"request_done\"").unwrap();

        let frames = read_response_frames(file.path()).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(validate_early_report(&frames[0]).is_ok());
    }

    #[test]
    fn report_reader_rejects_terminated_malformed_json() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "{{").unwrap();
        assert!(read_response_frames(file.path()).is_err());
    }

    #[test]
    fn strict_report_reader_rejects_partial_tail_and_blank_records() {
        let file = NamedTempFile::new().unwrap();
        fs::write(file.path(), request_done_json()).unwrap();
        assert!(read_response_frames_strict(file.path()).is_err());

        fs::write(
            file.path(),
            format!("{}\n\n{}\n", request_done_json(), request_done_json()),
        )
        .unwrap();
        assert!(read_response_frames_strict(file.path()).is_err());
    }

    #[test]
    fn pre_release_report_file_must_be_exactly_empty() {
        let temp = tempfile::tempdir().unwrap();
        assert!(require_no_report(&temp.path().join("missing.jsonl")).is_err());

        let mut file = NamedTempFile::new().unwrap();
        assert!(require_no_report(file.path()).is_ok());

        write!(file, "{{").unwrap();
        assert!(require_no_report(file.path()).is_err());

        file.as_file_mut().set_len(0).unwrap();
        fs::write(file.path(), b"\n \n").unwrap();
        assert!(require_no_report(file.path()).is_err());

        fs::write(file.path(), format!("{}\n", request_done_json())).unwrap();
        assert!(require_no_report(file.path()).is_err());
    }

    #[test]
    fn report_pair_requires_distinct_requests_on_the_same_worker() {
        let early = request_done(7, 1, 123, true, None);
        let probe = request_done(8, 1, 123, false, None);
        assert!(validate_report_pair(&[early, probe]).is_ok());

        let duplicate = request_done(7, 1, 123, false, None);
        assert!(validate_report_pair(&[request_done(7, 1, 123, true, None), duplicate]).is_err());

        for replacement in [
            request_done_in_slot(8, 1, 1, 123, false, None),
            request_done_in_slot(8, 0, 2, 123, false, None),
            request_done_in_slot(8, 0, 1, 124, false, None),
        ] {
            assert!(
                validate_report_pair(&[request_done(7, 1, 123, true, None), replacement]).is_err()
            );
        }
    }

    #[test]
    fn report_pair_requires_early_then_ordinary_terminal_reports() {
        let early = request_done(7, 1, 123, true, None);
        let probe = request_done(8, 1, 123, false, None);
        assert!(validate_report_pair(&[probe, early]).is_err());
        assert!(validate_report_pair(&[request_done(7, 1, 123, true, None)]).is_err());
        assert!(
            validate_report_pair(&[
                request_done(7, 1, 123, true, None),
                request_done(8, 1, 123, false, None),
                request_done(9, 1, 123, false, None),
            ])
            .is_err()
        );

        let shutdown = ShutdownRelay {
            reason: Some("test".to_owned()),
            graceful_remaining_ns: Some(1),
            hard_remaining_ns: Some(1),
            cancel: false,
            force: false,
        };
        let probe = request_done(8, 1, 123, false, Some(shutdown));
        assert!(validate_report_pair(&[request_done(7, 1, 123, true, None), probe]).is_err());
    }

    #[test]
    fn report_pair_rejects_shutdown_and_failed_terminal_state() {
        let shutdown = ShutdownRelay {
            reason: Some("test".to_owned()),
            graceful_remaining_ns: Some(1),
            hard_remaining_ns: Some(1),
            cancel: false,
            force: false,
        };
        let early = request_done(7, 1, 123, true, Some(shutdown));
        assert!(validate_report_pair(&[early, request_done(8, 1, 123, false, None)]).is_err());

        let failures = [
            probe_report(|report| report.status_code = 500),
            probe_report(|report| report.exit_status = 1),
            probe_report(|report| report.php_success = false),
            probe_report(|report| report.finalized_early = true),
            probe_report(|report| report.aborted = true),
            probe_report(|report| report.client_closed = true),
            probe_report(|report| report.timed_out = true),
            probe_report(|report| report.post_finish_duration_ns = Some(1)),
            probe_report(|report| report.abort_reason = Some(WorkerAbortReason::HostAbort)),
        ];
        for probe in failures {
            assert!(validate_report_pair(&[request_done(7, 1, 123, true, None), probe]).is_err());
        }
    }

    fn probe_report(update: impl FnOnce(&mut WorkerExecutionReport)) -> WorkerResponseFrame {
        let mut frame = request_done(8, 1, 123, false, None);
        let WorkerResponseFrame::RequestDone { report, .. } = &mut frame else {
            unreachable!();
        };
        update(report);

        frame
    }

    fn client_closed_report(
        update: impl FnOnce(&mut WorkerExecutionReport),
    ) -> WorkerResponseFrame {
        let mut frame = request_done(8, 1, 123, false, None);
        let WorkerResponseFrame::RequestDone { report, .. } = &mut frame else {
            unreachable!();
        };
        report.client_closed = true;
        update(report);

        frame
    }

    fn request_done(
        request_id: u64,
        generation: u64,
        pid: u32,
        finalized_early: bool,
        shutdown: Option<ShutdownRelay>,
    ) -> WorkerResponseFrame {
        request_done_in_slot(request_id, 0, generation, pid, finalized_early, shutdown)
    }

    fn request_done_in_slot(
        request_id: u64,
        slot_id: u32,
        generation: u64,
        pid: u32,
        finalized_early: bool,
        shutdown: Option<ShutdownRelay>,
    ) -> WorkerResponseFrame {
        let mut report = WorkerExecutionReport::success(200);
        report.finalized_early = finalized_early;
        report.post_finish_duration_ns = finalized_early.then_some(42);

        WorkerResponseFrame::RequestDone {
            request_id,
            identity: WorkerIdentity::new(
                slot_id,
                NonZeroU64::new(generation).unwrap(),
                NonZeroU32::new(pid).unwrap(),
            ),
            report,
            shutdown,
        }
    }

    fn request_done_json() -> &'static str {
        r#"{"kind":"request_done","request_id":7,"identity":{"slot_id":0,"generation":1,"pid":123},"report":{"status_code":200,"exit_status":0,"php_success":true,"finalized_early":true,"aborted":false,"client_closed":false,"timed_out":false,"post_finish_duration_ns":42,"abort_reason":null,"messages":[]},"shutdown":null}"#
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
    fn terminating_server_guard_releases_blocked_fixture_first() {
        let temp = tempfile::tempdir().unwrap();
        let release = temp.path().join("release");
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "tests::child_guard_helper", "--nocapture"])
            .env("RIPHT_XTASK_CHILD_HELPER", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ChildGuard::spawn(&mut command).unwrap();
        child.release_on_terminate(release.clone());
        child.terminate().unwrap();
        assert_eq!(fs::read(release).unwrap(), b"release");
        assert!(child.child.is_none());
    }

    #[test]
    fn server_guard_updates_release_ownership_for_the_second_finish() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.release");
        let second = temp.path().join("second.release");
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "tests::child_guard_helper", "--nocapture"])
            .env("RIPHT_XTASK_CHILD_HELPER", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ChildGuard::spawn(&mut command).unwrap();
        child.release_on_terminate(first.clone());
        child.release_on_terminate(second.clone());
        child.terminate().unwrap();
        assert!(!first.exists());
        assert_eq!(fs::read(second).unwrap(), b"release");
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
