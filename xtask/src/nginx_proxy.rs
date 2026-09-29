#[cfg(test)]
use std::{num::NonZeroUsize, sync::mpsc::SyncSender};

use std::{
    error::Error,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use clap::Args;
use getrandom::fill;
use ripht_php_protocol::WorkerResponseFrame;
use socket2::SockRef;

use super::{
    ChildGuard, DEFAULT_HOLD_MS, DynResult, READINESS_ATTEMPTS, READINESS_DELAY, build_sink_http,
    cancellation_flag, check_cancelled, parse_nonzero_u16, parse_nonzero_u64, php_string,
    print_log, read_report_file_strict, read_response_frames, read_response_frames_strict,
    require_absent, require_command, require_success, spawn_curl, spawn_server, validate_binary,
    validate_finished_response, validate_probe_report, validate_report_pair, wait_for_path,
    wait_observation_window, wait_tcp_ready, workspace_root,
};

const DEFAULT_RIPHT_PORT: u16 = 19_090;
const DEFAULT_NGINX_PORT: u16 = 19_091;
const DEFAULT_IMAGE: &str = "docker.io/library/nginx:1.28.3-alpine3.23@sha256:a8b39bd9cf0f83869a2162827a0caf6137ddf759d50a171451b335cecc87d236";
const OWNER_LABEL: &str = "io.ripht.xtask.nginx-proof-owner";
const RESPONSE_HEADER_LIMIT: usize = 64 * 1024;
const RESPONSE_HEADER_COUNT_LIMIT: usize = 64;
const UPLOAD_BODY_SIZE: usize = 64 * 1024;
const LARGE_BODY_SIZE: usize = 16 * 1024 * 1024;
const RAW_IO_POLL: Duration = Duration::from_millis(25);
const UPLOAD_IO_TIMEOUT: Duration = Duration::from_secs(15);
const RESPONSE_SPILL_IO_TIMEOUT: Duration = Duration::from_secs(30);
const SSE_IO_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReadTimeoutObservation {
    attempt: NonZeroUsize,
    error_kind: io::ErrorKind,
}

struct SocketDeadline<'a> {
    cancelled: &'a AtomicBool,
    deadline: Instant,
    operation: &'static str,
    #[cfg(test)]
    read_timeout_observer: Option<SyncSender<ReadTimeoutObservation>>,
}

impl<'a> SocketDeadline<'a> {
    fn after(
        cancelled: &'a AtomicBool,
        timeout: Duration,
        operation: &'static str,
    ) -> io::Result<Self> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{operation} timeout must be nonzero"),
            ));
        }
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{operation} deadline overflowed"),
            )
        })?;

        Ok(Self {
            cancelled,
            deadline,
            operation,
            #[cfg(test)]
            read_timeout_observer: None,
        })
    }

    #[cfg(test)]
    fn with_read_timeout_observer(mut self, observer: SyncSender<ReadTimeoutObservation>) -> Self {
        self.read_timeout_observer = Some(observer);
        self
    }

    fn connect(&self, address: SocketAddr) -> io::Result<TcpStream> {
        loop {
            let timeout = self.poll_timeout()?;
            let result = TcpStream::connect_timeout(&address, timeout);
            self.check_state()?;
            match result {
                Ok(stream) => return Ok(stream),
                Err(error) if is_retryable_io(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn read(&self, stream: &mut TcpStream, buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(test)]
        let mut read_attempt = 0usize;

        loop {
            let timeout = self.poll_timeout()?;
            stream.set_read_timeout(Some(timeout))?;
            self.check_state()?;
            #[cfg(test)]
            let read_attempt = {
                read_attempt = read_attempt.checked_add(1).ok_or_else(|| {
                    io::Error::other(format!("{} read attempt overflowed", self.operation))
                })?;
                NonZeroUsize::new(read_attempt).ok_or_else(|| {
                    io::Error::other(format!("{} read attempt was zero", self.operation))
                })?
            };
            let result = stream.read(buffer);
            self.check_state()?;
            match result {
                Ok(read) => return Ok(read),
                Err(error) if is_retryable_io(&error) => {
                    #[cfg(test)]
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && let Some(observer) = &self.read_timeout_observer
                    {
                        let _ = observer.try_send(ReadTimeoutObservation {
                            attempt: read_attempt,
                            error_kind: error.kind(),
                        });
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn write_all(&self, stream: &mut TcpStream, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let timeout = self.poll_timeout()?;
            stream.set_write_timeout(Some(timeout))?;
            self.check_state()?;
            let result = stream.write(bytes);
            self.check_state()?;
            match result {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!("{} wrote zero bytes", self.operation),
                    ));
                }
                Ok(written) => bytes = &bytes[written..],
                Err(error) if is_retryable_io(&error) => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn poll_timeout(&self) -> io::Result<Duration> {
        self.remaining().map(|remaining| remaining.min(RAW_IO_POLL))
    }

    fn check_state(&self) -> io::Result<()> {
        self.remaining().map(drop)
    }

    fn remaining(&self) -> io::Result<Duration> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("{} cancelled", self.operation),
            ));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} timed out", self.operation),
            ));
        }

        Ok(remaining)
    }
}

fn is_retryable_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[derive(Debug, Args)]
pub(super) struct NginxProxy {
    #[arg(long, default_value_t = DEFAULT_RIPHT_PORT, value_parser = parse_nonzero_u16)]
    ripht_port: u16,

    #[arg(long, default_value_t = DEFAULT_NGINX_PORT, value_parser = parse_nonzero_u16)]
    nginx_port: u16,

    /// Use an existing sink-http executable instead of building one.
    #[arg(long)]
    binary: Option<PathBuf>,

    /// Minimum observation window during which the worker must remain occupied.
    #[arg(long, default_value_t = DEFAULT_HOLD_MS, value_parser = parse_hold_ms)]
    hold_ms: u64,

    #[arg(long, default_value = DEFAULT_IMAGE)]
    nginx_image: String,
}

fn parse_hold_ms(value: &str) -> Result<u64, String> {
    let value = parse_nonzero_u64(value)?;
    (value <= 60_000)
        .then_some(value)
        .ok_or_else(|| "hold-ms must not exceed 60000".to_owned())
}

enum ContainerOwnership {
    Pending {
        token: String,
        cid_dir: tempfile::TempDir,
    },
    Exact {
        id: String,
    },
    Removed,
}

struct ContainerGuard {
    ownership: ContainerOwnership,
}

impl ContainerGuard {
    fn create(arguments: &[String], cancelled: &AtomicBool) -> DynResult<Self> {
        let token = owner_token()?;
        let cid_dir = tempfile::tempdir()?;
        let cidfile = cid_dir.path().join("container.cid");
        let mut guard = Self {
            ownership: ContainerOwnership::Pending { token, cid_dir },
        };
        let mut command = Command::new("docker");
        command
            .args(["create", "--pull", "never", "--cidfile"])
            .arg(&cidfile)
            .args(["--label", &guard.owner_label()?])
            .args(arguments);
        let output = match run_command_capture(&mut command, cancelled, "docker create") {
            Ok(output) => output,
            Err(primary) => {
                let ambiguous = cancelled.load(Ordering::SeqCst);
                return Err(guard.combine_cleanup_error(primary, ambiguous));
            }
        };
        if let Err(primary) = require_output_success("docker create", &output) {
            return Err(guard.combine_cleanup_error(primary, false));
        }
        let id = match (|| -> DynResult<String> {
            let id = String::from_utf8(output.stdout)?.trim().to_owned();
            validate_container_id(&id)?;
            let cid = fs::read_to_string(&cidfile)?.trim().to_owned();
            validate_container_id(&cid)?;
            if id != cid {
                return Err(
                    io::Error::other("docker stdout and cidfile container IDs differed").into(),
                );
            }
            guard.require_owned_id(&id)?;
            Ok(id)
        })() {
            Ok(id) => id,
            Err(primary) => return Err(guard.combine_cleanup_error(primary, false)),
        };
        guard.record_exact(id)?;

        Ok(guard)
    }

    fn id(&self) -> &str {
        match &self.ownership {
            ContainerOwnership::Exact { id } => id,
            ContainerOwnership::Pending { .. } | ContainerOwnership::Removed => {
                panic!("container ID is available only after exact ownership")
            }
        }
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
        let id = match &self.ownership {
            ContainerOwnership::Pending { .. } => return self.cleanup_pending(false),
            ContainerOwnership::Exact { id } => id,
            ContainerOwnership::Removed => return Ok(()),
        };
        let output = Command::new("docker")
            .args(["rm", "--force", id])
            .stdin(Stdio::null())
            .output()?;
        self.record_removal(require_cleanup_success("docker rm --force", &output))
    }

    fn owner_label(&self) -> DynResult<String> {
        let ContainerOwnership::Pending { token, .. } = &self.ownership else {
            return Err(io::Error::other("owner label requested outside pending state").into());
        };
        Ok(format!("{OWNER_LABEL}={token}"))
    }

    fn pending_parts(&self) -> DynResult<(&str, &Path)> {
        let ContainerOwnership::Pending { token, cid_dir } = &self.ownership else {
            return Err(io::Error::other("pending ownership was already resolved").into());
        };
        Ok((token, cid_dir.path()))
    }

    fn record_exact(&mut self, id: String) -> DynResult<()> {
        validate_container_id(&id)?;
        if !matches!(self.ownership, ContainerOwnership::Pending { .. }) {
            return Err(io::Error::other("exact ownership requires pending ownership").into());
        }
        self.ownership = ContainerOwnership::Exact { id };
        Ok(())
    }

    fn record_removal(&mut self, result: DynResult<()>) -> DynResult<()> {
        result?;
        self.ownership = ContainerOwnership::Removed;
        Ok(())
    }

    fn combine_cleanup_error(
        &mut self,
        primary: Box<dyn Error>,
        ambiguous: bool,
    ) -> Box<dyn Error> {
        match self.cleanup_pending(ambiguous) {
            Ok(()) => primary,
            Err(cleanup) => io::Error::other(format!(
                "{primary}; pending container cleanup also failed: {cleanup}"
            ))
            .into(),
        }
    }

    fn cleanup_pending(&mut self, ambiguous: bool) -> DynResult<()> {
        let attempts = if ambiguous { READINESS_ATTEMPTS } else { 1 };
        for attempt in 0..attempts {
            let candidate = self.pending_candidate()?;
            if let Some(id) = candidate {
                self.require_owned_id(&id)?;
                let output = Command::new("docker")
                    .args(["rm", "--force", &id])
                    .stdin(Stdio::null())
                    .output()?;
                require_cleanup_success("docker rm --force", &output)?;
                self.ownership = ContainerOwnership::Removed;
                return Ok(());
            }
            if attempt + 1 < attempts {
                thread::sleep(READINESS_DELAY);
            }
        }
        self.ownership = ContainerOwnership::Removed;
        Ok(())
    }

    fn pending_candidate(&self) -> DynResult<Option<String>> {
        let (token, cid_dir) = self.pending_parts()?;
        let cidfile = cid_dir.join("container.cid");
        if cidfile.exists() {
            let id = fs::read_to_string(cidfile)?.trim().to_owned();
            if !id.is_empty() {
                validate_container_id(&id)?;
                return Ok(Some(id));
            }
        }

        let filter = format!("label={OWNER_LABEL}={token}");
        let output = Command::new("docker")
            .args([
                "container",
                "ls",
                "--all",
                "--quiet",
                "--no-trunc",
                "--filter",
                &filter,
            ])
            .stdin(Stdio::null())
            .output()?;
        require_cleanup_success("docker container label query", &output)?;
        parse_single_container_id(&output.stdout)
    }

    fn require_owned_id(&self, id: &str) -> DynResult<()> {
        validate_container_id(id)?;
        let (token, _) = self.pending_parts()?;
        let format = format!("{{{{ index .Config.Labels \"{OWNER_LABEL}\" }}}}");
        let output = Command::new("docker")
            .args(["container", "inspect", "--format", &format, id])
            .stdin(Stdio::null())
            .output()?;
        require_cleanup_success("docker container owner inspection", &output)?;
        authorize_owner_label(token, String::from_utf8(output.stdout)?.trim())
    }
}

fn owner_token() -> DynResult<String> {
    let mut bytes = [0_u8; 24];
    fill(&mut bytes)?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut token, "{byte:02x}")?;
    }
    Ok(token)
}

fn parse_single_container_id(bytes: &[u8]) -> DynResult<Option<String>> {
    let text = std::str::from_utf8(bytes)?;
    let mut ids = text.lines().filter(|line| !line.is_empty());
    let Some(id) = ids.next() else {
        return Ok(None);
    };
    validate_container_id(id)?;
    if ids.next().is_some() {
        return Err(io::Error::other("ownership label matched multiple containers").into());
    }
    Ok(Some(id.to_owned()))
}

fn authorize_owner_label(expected: &str, actual: &str) -> DynResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::other("container ownership label did not match").into())
    }
}

fn require_cleanup_success(name: &str, output: &std::process::Output) -> DynResult<()> {
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{name} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
    .into())
}

fn finish_container(container: &mut ContainerGuard, primary: DynResult<()>) -> DynResult<()> {
    resolve_cleanup(primary, container.remove())
}

fn resolve_cleanup(primary: DynResult<()>, cleanup: DynResult<()>) -> DynResult<()> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), Err(cleanup)) => Err(cleanup),
        (Err(primary), Err(cleanup)) => Err(io::Error::other(format!(
            "{primary}; container cleanup also failed: {cleanup}"
        ))
        .into()),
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

struct ProofContext<'a> {
    nginx_port: u16,
    hold_ms: u64,
    report_file: &'a Path,
    access_log: &'a Path,
    temp: &'a Path,
    cancelled: &'a AtomicBool,
}

struct FinishMarkers<'a> {
    started: &'a Path,
    release: &'a Path,
    completed: &'a Path,
}

#[derive(Clone, Copy)]
enum BufferingCase {
    On,
    Off,
}

impl BufferingCase {
    fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

pub(super) fn run(args: NginxProxy) -> DynResult<()> {
    validate_ports_named(args.ripht_port, args.nginx_port, "Ripht", "nginx")?;
    require_command("curl")?;
    validate_nginx_image(&args.nginx_image)?;

    let cancelled = cancellation_flag()?;
    require_docker_20_10(&cancelled)?;
    pull_image(&args.nginx_image, &cancelled)?;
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
    let nginx_result = (|| -> DynResult<()> {
        nginx.start(&cancelled)?;
        wait_tcp_ready(args.nginx_port, &cancelled)?;

        let proof = ProofContext {
            nginx_port: args.nginx_port,
            hold_ms: args.hold_ms,
            report_file: &report_file,
            access_log: &nginx_log,
            temp: temp.path(),
            cancelled: &cancelled,
        };
        ripht.release_on_terminate(fixture.finish_on_release.clone());
        prove_finish_through_nginx(
            &proof,
            BufferingCase::On,
            FinishMarkers {
                started: &fixture.finish_on_started,
                release: &fixture.finish_on_release,
                completed: &fixture.finish_on_completed,
            },
        )?;
        ripht.release_on_terminate(fixture.finish_off_release.clone());
        prove_finish_through_nginx(
            &proof,
            BufferingCase::Off,
            FinishMarkers {
                started: &fixture.finish_off_started,
                release: &fixture.finish_off_release,
                completed: &fixture.finish_off_completed,
            },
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
    if nginx_result.is_err() {
        print_log("Ripht", &ripht_log);
        print_log("nginx", &temp.path().join("nginx-error.log"));
    }
    finish_container(&mut nginx, nginx_result)?;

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

fn pull_image(image: &str, cancelled: &AtomicBool) -> DynResult<()> {
    let mut command = Command::new("docker");
    command.args(["pull", image]);
    let output = run_command_capture(&mut command, cancelled, "docker pull")?;
    require_output_success("docker pull", &output)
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
    let validation = (|| -> DynResult<()> {
        let output = container.start_attached(cancelled)?;
        require_output_success("nginx configuration validation", &output)
    })();
    finish_container(&mut container, validation)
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

fn prove_finish_through_nginx(
    proof: &ProofContext<'_>,
    case: BufferingCase,
    markers: FinishMarkers<'_>,
) -> DynResult<()> {
    let mode = case.name();
    let report_snapshot = fs::read(proof.report_file)?;
    let before = read_report_file_strict(proof.report_file)?.len();
    let body = proof.temp.join(format!("finish-{mode}.body"));
    let headers = proof.temp.join(format!("finish-{mode}.headers"));
    let mut finish = spawn_curl(
        &format!("http://127.0.0.1:{}/finish-{mode}", proof.nginx_port),
        &body,
        Some(&headers),
    )?;
    require_success(
        &format!("nginx proxy_buffering {mode} early-finish request"),
        &finish.wait_interruptible(proof.cancelled)?,
    )?;
    validate_finished_response(&body, &headers)?;
    wait_for_path(
        markers.started,
        "nginx continuation-start marker",
        proof.cancelled,
    )?;
    wait_for_log_entry(
        proof.access_log,
        &format!("/finish-{mode}"),
        proof.cancelled,
    )?;
    require_absent(markers.completed, "nginx continuation-complete marker")?;
    require_report_bytes_unchanged(proof.report_file, &report_snapshot)?;

    let probe_body = proof.temp.join(format!("probe-{mode}.body"));
    let mut probe = spawn_curl(
        &format!("http://127.0.0.1:{}/probe-{mode}", proof.nginx_port),
        &probe_body,
        None,
    )?;
    wait_observation_window(Duration::from_millis(proof.hold_ms), proof.cancelled)?;
    if probe.try_wait()?.is_some() {
        return Err(io::Error::other(format!(
            "proxy_buffering {mode} probe completed while PHP held the worker"
        ))
        .into());
    }

    fs::write(markers.release, b"release")?;
    wait_for_path(
        markers.completed,
        "nginx continuation-complete marker",
        proof.cancelled,
    )?;
    wait_for_report_count(proof.report_file, before + 1, proof.cancelled)?;
    require_success(
        "nginx queued probe",
        &probe.wait_interruptible(proof.cancelled)?,
    )?;
    if fs::read(&probe_body)? != b"probe" {
        return Err(io::Error::other("nginx queued probe returned an unexpected body").into());
    }
    wait_for_report_count(proof.report_file, before + 2, proof.cancelled)?;
    let frames = read_response_frames_strict(proof.report_file)?;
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
    let body_size = UPLOAD_BODY_SIZE;
    let first_size = 48 * 1024;
    let mut request_body = vec![b'A'; first_size];
    request_body.extend(vec![b'Z'; body_size - first_size]);
    let prefix = SocketDeadline::after(cancelled, UPLOAD_IO_TIMEOUT, "upload prefix")?;
    let mut stream = prefix.connect(SocketAddr::from(([127, 0, 0, 1], nginx_port)))?;
    let headers = format!(
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {body_size}\r\nConnection: close\r\n\r\n"
    );
    prefix.write_all(&mut stream, headers.as_bytes())?;
    prefix.write_all(&mut stream, &request_body[..first_size])?;
    wait_for_client_temp_warning(&temp.join("nginx-error.log"), cancelled)?;
    require_absent(dispatched, "PHP upload dispatch marker")?;
    require_report_bytes_unchanged(report_file, &report_snapshot)?;

    let completion = SocketDeadline::after(cancelled, UPLOAD_IO_TIMEOUT, "upload completion")?;
    completion.write_all(&mut stream, &request_body[first_size..])?;
    let response = read_http_response(&mut stream, UPLOAD_BODY_SIZE, &completion)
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
    let deadline = SocketDeadline::after(cancelled, RESPONSE_SPILL_IO_TIMEOUT, "response spill")?;
    let mut stream = deadline.connect(SocketAddr::from(([127, 0, 0, 1], nginx_port)))?;
    SockRef::from(&stream).set_recv_buffer_size(32 * 1024)?;
    deadline.write_all(
        &mut stream,
        b"GET /large HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )?;
    wait_for_proxy_temp_warning(&temp.join("nginx-error.log"), cancelled)?;
    let response = read_http_response(&mut stream, LARGE_BODY_SIZE, &deadline)
        .map_err(|error| io::Error::other(format!("response spill response failed: {error}")))?;
    if response.len() != LARGE_BODY_SIZE || response.iter().any(|byte| *byte != b'R') {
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
    let deadline = SocketDeadline::after(cancelled, SSE_IO_TIMEOUT, "SSE first event")?;
    let mut stream = deadline.connect(SocketAddr::from(([127, 0, 0, 1], nginx_port)))?;
    deadline.write_all(
        &mut stream,
        b"GET /sse HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )?;
    read_until_marker(
        &mut stream,
        b"data: first\n\n",
        RESPONSE_HEADER_LIMIT,
        &deadline,
    )?;
    drop(stream);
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

fn read_http_response(
    stream: &mut TcpStream,
    max_body_size: usize,
    deadline: &SocketDeadline<'_>,
) -> DynResult<Vec<u8>> {
    let wire_limit = max_body_size
        .checked_add(RESPONSE_HEADER_LIMIT)
        .and_then(|limit| limit.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "response limit overflow"))?;
    let mut response = Vec::new();
    let mut buffer = [0; 8 * 1024];
    while response.len() < wire_limit {
        let available = (wire_limit - response.len()).min(buffer.len());
        let read = deadline.read(stream, &mut buffer[..available])?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&buffer[..read]);
    }
    if response.len() == wire_limit {
        return Err(io::Error::other("HTTP response exceeded its bounded wire limit").into());
    }
    parse_http_response(&response, max_body_size)
}

fn read_until_marker(
    stream: &mut TcpStream,
    marker: &[u8],
    limit: usize,
    deadline: &SocketDeadline<'_>,
) -> DynResult<Vec<u8>> {
    if marker.is_empty() || limit == usize::MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid marker limit").into());
    }
    let wire_limit = limit + 1;
    let mut observed = Vec::new();
    let mut buffer = [0; 8 * 1024];
    loop {
        if observed.len() == wire_limit {
            return Err(io::Error::other("SSE first event exceeded the wire limit").into());
        }
        if observed
            .windows(marker.len())
            .any(|window| window == marker)
        {
            return Ok(observed);
        }
        let available = (wire_limit - observed.len()).min(buffer.len());
        let read = deadline.read(stream, &mut buffer[..available])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "SSE response ended before the first event",
            )
            .into());
        }
        observed.extend_from_slice(&buffer[..read]);
    }
}

fn parse_http_response(response: &[u8], max_body_size: usize) -> DynResult<Vec<u8>> {
    let wire_limit = max_body_size
        .checked_add(RESPONSE_HEADER_LIMIT)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "response limit overflow"))?;
    if response.len() > wire_limit {
        return Err(io::Error::other("HTTP response exceeded its bounded wire limit").into());
    }

    let mut headers = [httparse::EMPTY_HEADER; RESPONSE_HEADER_COUNT_LIMIT];
    let mut parsed = httparse::Response::new(&mut headers);
    let header_len = match parsed.parse(response)? {
        httparse::Status::Complete(length) => length,
        httparse::Status::Partial => {
            return Err(io::Error::other("HTTP response headers were incomplete").into());
        }
    };
    if header_len > RESPONSE_HEADER_LIMIT {
        return Err(io::Error::other("HTTP response headers exceeded the limit").into());
    }
    if parsed.version != Some(1) || parsed.code != Some(200) {
        return Err(io::Error::other("HTTP response was not exactly HTTP/1.1 200").into());
    }

    let content_length = single_header(parsed.headers, "content-length")?
        .map(parse_content_length)
        .transpose()?;
    let transfer_encoding = single_header(parsed.headers, "transfer-encoding")?;
    if content_length.is_some() && transfer_encoding.is_some() {
        return Err(io::Error::other(
            "HTTP response combined Content-Length and Transfer-Encoding",
        )
        .into());
    }
    let body = &response[header_len..];
    if let Some(value) = transfer_encoding {
        if !trim_ows(value).eq_ignore_ascii_case(b"chunked") {
            return Err(
                io::Error::other("HTTP response used an unsupported transfer coding").into(),
            );
        }
        return decode_chunked(body, max_body_size);
    }
    if let Some(length) = content_length {
        if length > max_body_size {
            return Err(io::Error::other("HTTP response body exceeded the limit").into());
        }
        if body.len() != length {
            return Err(io::Error::other(format!(
                "HTTP response Content-Length was {length}, observed {} bytes",
                body.len()
            ))
            .into());
        }
    } else if body.len() > max_body_size {
        return Err(io::Error::other("close-delimited HTTP response exceeded the limit").into());
    }
    Ok(body.to_vec())
}

fn single_header<'a>(
    headers: &'a [httparse::Header<'a>],
    name: &str,
) -> DynResult<Option<&'a [u8]>> {
    let mut values = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let value = values.next().map(|header| header.value);
    if values.next().is_some() {
        return Err(io::Error::other(format!("HTTP response repeated the {name} header")).into());
    }
    Ok(value)
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while value
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        value = &value[1..];
    }
    while value
        .last()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        value = &value[..value.len() - 1];
    }
    value
}

fn parse_content_length(value: &[u8]) -> DynResult<usize> {
    let value = trim_ows(value);
    if value.is_empty() || value.iter().any(|byte| !byte.is_ascii_digit()) {
        return Err(io::Error::other("HTTP response Content-Length was not strict decimal").into());
    }
    value.iter().try_fold(0usize, |length, byte| {
        length
            .checked_mul(10)
            .and_then(|length| length.checked_add(usize::from(*byte - b'0')))
            .ok_or_else(|| io::Error::other("HTTP response Content-Length overflowed").into())
    })
}

fn decode_chunked(mut bytes: &[u8], max_body_size: usize) -> DynResult<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = bytes
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| io::Error::other("invalid chunk header"))?;
        let size_line = &bytes[..line_end];
        if size_line.is_empty() || size_line.iter().any(|byte| !byte.is_ascii_hexdigit()) {
            return Err(io::Error::other("chunk size must contain only hexadecimal digits").into());
        }
        let chunk_size = httparse::parse_chunk_size(bytes)
            .map_err(|_| io::Error::other("invalid chunk size"))?;
        let (consumed, size) = match chunk_size {
            httparse::Status::Complete(parsed) => parsed,
            httparse::Status::Partial => {
                return Err(io::Error::other("chunk size was incomplete").into());
            }
        };
        if consumed != line_end + 2 {
            return Err(io::Error::other("chunk size parser did not consume its line").into());
        }
        bytes = &bytes[consumed..];
        if size == 0 {
            if bytes != b"\r\n" {
                return Err(io::Error::other(
                    "chunked response used trailers or had trailing bytes",
                )
                .into());
            }
            return Ok(body);
        }
        let size = usize::try_from(size)
            .map_err(|_| io::Error::other("chunk size exceeded this platform"))?;
        let next_length = body
            .len()
            .checked_add(size)
            .ok_or_else(|| io::Error::other("decoded chunk length overflowed"))?;
        if next_length > max_body_size {
            return Err(io::Error::other("decoded chunked body exceeded the limit").into());
        }
        let framed_length = size
            .checked_add(2)
            .ok_or_else(|| io::Error::other("chunk frame length overflowed"))?;
        if bytes.len() < framed_length || &bytes[size..framed_length] != b"\r\n" {
            return Err(io::Error::other("invalid chunk body").into());
        }
        body.extend_from_slice(&bytes[..size]);
        bytes = &bytes[framed_length..];
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        num::{NonZeroU32, NonZeroU64},
        sync::{Arc, mpsc},
    };

    use clap::Parser;
    use ripht_php_protocol::{WorkerAbortReason, WorkerExecutionReport, WorkerIdentity};
    use tempfile::NamedTempFile;

    use crate::{Cli, Task};

    use super::*;

    #[test]
    fn cli_defaults_and_limits_are_stable() {
        let cli = Cli::try_parse_from(["xtask", "nginx-proxy"]).unwrap();
        let Task::NginxProxy(args) = cli.command else {
            panic!("unexpected task");
        };
        assert_eq!(args.ripht_port, DEFAULT_RIPHT_PORT);
        assert_eq!(args.nginx_port, DEFAULT_NGINX_PORT);
        assert_eq!(args.hold_ms, DEFAULT_HOLD_MS);
        assert_eq!(args.nginx_image, DEFAULT_IMAGE);
        assert!(args.binary.is_none());
        assert_eq!(parse_hold_ms("1").unwrap(), 1);
        assert_eq!(parse_hold_ms("60000").unwrap(), 60_000);
        assert!(parse_hold_ms("60001").is_err());
    }

    #[test]
    fn cli_rejects_zero_values_and_equal_ports() {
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
    fn image_ids_and_owner_tokens_are_strict() {
        assert!(validate_nginx_image(DEFAULT_IMAGE).is_ok());
        assert!(validate_nginx_image("nginx:latest").is_err());
        assert!(validate_nginx_image("nginx@sha256:abc").is_err());
        assert!(validate_nginx_image(&format!("nginx@sha256:{} ", "a".repeat(64))).is_err());
        assert!(validate_container_id(&"a".repeat(64)).is_ok());
        assert!(validate_container_id(&"a".repeat(63)).is_err());
        assert!(validate_container_id(&format!("{}g", "a".repeat(63))).is_err());

        let first = owner_token().unwrap();
        let second = owner_token().unwrap();
        assert_eq!(first.len(), 48);
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_ne!(first, second);
    }

    #[test]
    fn owner_authorization_and_id_query_fail_closed() {
        let id = "a".repeat(64);
        assert_eq!(parse_single_container_id(b"").unwrap(), None);
        assert_eq!(
            parse_single_container_id(format!("{id}\n").as_bytes()).unwrap(),
            Some(id.clone())
        );
        assert!(
            parse_single_container_id(format!("{id}\n{}\n", "b".repeat(64)).as_bytes()).is_err()
        );
        assert!(parse_single_container_id(b"short\n").is_err());
        assert!(authorize_owner_label("owner", "owner").is_ok());
        assert!(authorize_owner_label("owner", "foreign").is_err());
        assert!(authorize_owner_label("owner", "").is_err());
    }

    #[test]
    fn pending_state_transitions_only_to_a_valid_exact_id() {
        let mut guard = ContainerGuard {
            ownership: ContainerOwnership::Pending {
                token: "owner".to_owned(),
                cid_dir: tempfile::tempdir().unwrap(),
            },
        };
        assert!(guard.record_exact("short".to_owned()).is_err());
        guard.record_exact("a".repeat(64)).unwrap();
        assert_eq!(guard.id(), "a".repeat(64));
        assert!(guard.record_exact("b".repeat(64)).is_err());
        guard.ownership = ContainerOwnership::Removed;
    }

    #[test]
    fn failed_exact_removal_retains_ownership_for_retry() {
        let id = "a".repeat(64);
        let mut guard = ContainerGuard {
            ownership: ContainerOwnership::Exact { id: id.clone() },
        };
        assert!(
            guard
                .record_removal(Err(io::Error::other("transient failure").into()))
                .is_err()
        );
        assert_eq!(guard.id(), id);
        guard.record_removal(Ok(())).unwrap();
        assert!(matches!(guard.ownership, ContainerOwnership::Removed));
    }

    #[test]
    fn primary_and_cleanup_results_preserve_both_failures() {
        assert!(resolve_cleanup(Ok(()), Ok(())).is_ok());
        let primary =
            resolve_cleanup(Err(io::Error::other("primary failed").into()), Ok(())).unwrap_err();
        assert_eq!(primary.to_string(), "primary failed");

        let cleanup =
            resolve_cleanup(Ok(()), Err(io::Error::other("cleanup failed").into())).unwrap_err();
        assert_eq!(cleanup.to_string(), "cleanup failed");

        let combined = resolve_cleanup(
            Err(io::Error::other("primary failed").into()),
            Err(io::Error::other("cleanup failed").into()),
        )
        .unwrap_err();
        assert!(combined.to_string().contains("primary failed"));
        assert!(combined.to_string().contains("cleanup failed"));
    }

    #[test]
    fn nginx_configuration_pins_proxy_boundaries() {
        let config = render_nginx_config();
        let proxy = render_proxy_config(DEFAULT_RIPHT_PORT);
        assert!(config.contains("listen 8080;"));
        assert!(config.contains("proxy_buffering on"));
        assert!(config.contains("proxy_buffering off"));
        assert!(!config.contains("client_body_in_file_only"));
        assert!(config.contains("proxy_ignore_client_abort off"));
        assert!(proxy.contains("proxy_http_version 1.1"));
        assert!(proxy.contains("proxy_set_header Connection \"\""));
        assert!(proxy.contains("proxy_ignore_headers X-Accel-Buffering"));
        assert!(proxy.contains(&format!(
            "proxy_pass http://host.docker.internal:{DEFAULT_RIPHT_PORT}"
        )));
    }

    #[test]
    fn common_container_arguments_are_cross_platform_and_unnamed() {
        let temp = tempfile::tempdir().unwrap();
        let arguments = nginx_container_arguments(DEFAULT_IMAGE, temp.path()).unwrap();
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--add-host", "host.docker.internal:host-gateway"])
        );
        assert!(arguments.windows(2).any(|pair| pair[0] == "--mount"));
        assert!(!arguments.iter().any(|argument| argument == "--name"));
        assert_eq!(
            proof_bind_addresses(19_090, 19_091),
            [("0.0.0.0", 19_090), ("127.0.0.1", 19_091)]
        );
    }

    #[test]
    fn report_snapshot_and_exact_total_reject_drift() {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{{\"kind\":").unwrap();
        let snapshot = fs::read(file.path()).unwrap();
        assert!(require_report_bytes_unchanged(file.path(), &snapshot).is_ok());
        write!(file, "changed").unwrap();
        assert!(require_report_bytes_unchanged(file.path(), &snapshot).is_err());
        let frames = vec![request_done(7), request_done(8)];
        assert!(require_exact_report_total(&frames, 2).is_ok());
        assert!(require_exact_report_total(&frames, 1).is_err());
    }

    #[test]
    fn client_closed_report_requires_exact_terminal_state() {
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
        ];
        for frame in failures {
            assert!(validate_client_closed_report(&frame).is_err());
        }
    }

    #[test]
    fn temp_tree_and_warning_matching_are_strict() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("1/02");
        fs::create_dir_all(&nested).unwrap();
        assert!(!tree_has_file(temp.path()).unwrap());
        fs::write(nested.join("temp"), b"x").unwrap();
        assert!(tree_has_file(temp.path()).unwrap());
        assert!(has_proxy_temp_warning(
            "buffered to a temporary file /proof/proxy-temp/1/file"
        ));
        assert!(has_client_temp_warning(
            "client request body is buffered to a temporary file /proof/client-temp/1/file"
        ));
    }

    fn response(headers: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!("HTTP/1.1 200 OK\r\n{headers}\r\n").into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn connected_streams() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let peer = thread::spawn(move || listener.accept().unwrap().0);
        let client = TcpStream::connect(address).unwrap();

        (client, peer.join().unwrap())
    }

    #[test]
    fn http_response_requires_exact_http11_success_and_complete_headers() {
        assert_eq!(
            parse_http_response(&response("Content-Length: 6\r\n", b"before"), 6).unwrap(),
            b"before"
        );
        for invalid in [
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n".as_slice(),
            b"HTTP/1.1 500 Nope\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 2000 Nope\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n",
        ] {
            assert!(parse_http_response(invalid, 0).is_err());
        }

        let too_many = format!(
            "HTTP/1.1 200 OK\r\n{}Content-Length: 0\r\n\r\n",
            (0..RESPONSE_HEADER_COUNT_LIMIT)
                .map(|index| format!("X-{index}: value\r\n"))
                .collect::<String>()
        );
        assert!(parse_http_response(too_many.as_bytes(), 0).is_err());
        let oversized = response(
            &format!(
                "X-Oversized: {}\r\nContent-Length: 0\r\n",
                "x".repeat(RESPONSE_HEADER_LIMIT)
            ),
            b"",
        );
        assert!(parse_http_response(&oversized, 0).is_err());
    }

    #[test]
    fn content_length_is_unique_decimal_exact_and_bounded() {
        for invalid in [
            response("Content-Length: 6\r\n", b"short"),
            response("Content-Length: 5\r\n", b"surplus"),
            response("Content-Length: 0\r\nContent-Length: 0\r\n", b""),
            response("Content-Length: 0\r\nContent-Length: 1\r\n", b""),
            response("Content-Length: 0, 0\r\n", b""),
            response("Content-Length: +0\r\n", b""),
            response("Content-Length: -0\r\n", b""),
            response("Content-Length: nope\r\n", b""),
            response(&format!("Content-Length: {}0\r\n", usize::MAX), b""),
            response("Content-Length: 7\r\n", b"1234567"),
        ] {
            assert!(parse_http_response(&invalid, 6).is_err());
        }
        assert_eq!(
            parse_http_response(&response("Content-Length: 0006\r\n", b"before"), 6).unwrap(),
            b"before"
        );
    }

    #[test]
    fn transfer_encoding_accepts_only_one_unambiguous_chunked_field() {
        assert_eq!(
            parse_http_response(
                &response(
                    "Transfer-Encoding: ChUnKeD\r\n",
                    b"6\r\nbefore\r\n0\r\n\r\n"
                ),
                6,
            )
            .unwrap(),
            b"before"
        );
        for headers in [
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            "Transfer-Encoding: \r\n",
            "Transfer-Encoding: gzip\r\n",
            "Transfer-Encoding: gzip, chunked\r\n",
            "Transfer-Encoding: chunked, gzip\r\n",
            "Transfer-Encoding: chunked\r\nContent-Length: 6\r\n",
        ] {
            assert!(
                parse_http_response(&response(headers, b"6\r\nbefore\r\n0\r\n\r\n"), 6,).is_err()
            );
        }
    }

    #[test]
    fn chunked_framing_is_bounded_and_fully_exhausted() {
        assert_eq!(
            decode_chunked(b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n", 6).unwrap(),
            b"abcdef"
        );
        assert_eq!(
            decode_chunked(b"A\r\n0123456789\r\n0\r\n\r\n", 10).unwrap(),
            b"0123456789"
        );
        assert_eq!(
            decode_chunked(b"a\r\n0123456789\r\n0\r\n\r\n", 10).unwrap(),
            b"0123456789"
        );
        for invalid in [
            b"6\r\nbefore\r\n".as_slice(),
            b"nope\r\n",
            b"10000000000000000\r\n",
            b"6\r\nbef",
            b"6\r\nbeforeXX0\r\n\r\n",
            b"6;name=value\r\nbefore\r\n0\r\n\r\n",
            b" 6\r\nbefore\r\n0\r\n\r\n",
            b"6 \r\nbefore\r\n0\r\n\r\n",
            b"6\t\r\nbefore\r\n0\r\n\r\n",
            b"0 \r\n\r\n",
            b"\r\n",
            b"6\r\nbefore\r\n0\r\n",
            b"6\r\nbefore\r\n0\r\nX-Trailer: value\r\n\r\n",
            b"6\r\nbefore\r\n0\r\n\r\ngarbage",
        ] {
            assert!(decode_chunked(invalid, 6).is_err());
        }
        assert!(decode_chunked(b"7\r\n1234567\r\n0\r\n\r\n", 6).is_err());
    }

    #[test]
    fn close_delimited_response_requires_eof_and_respects_the_bound() {
        assert_eq!(
            parse_http_response(&response("", b"before"), 6).unwrap(),
            b"before"
        );
        assert_eq!(parse_http_response(&response("", b""), 0).unwrap(), b"");
        assert!(parse_http_response(&response("", b"toolong"), 6).is_err());

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nbefore").unwrap();
            thread::sleep(Duration::from_millis(100));
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_millis(20), "close-delimited")
                .unwrap();
        let error = read_http_response(&mut stream, 6, &deadline).unwrap_err();
        peer.join().unwrap();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn socket_deadline_reads_a_complete_multi_read_response() {
        let (mut client, mut peer) = connected_streams();
        let writer = thread::spawn(move || {
            peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nbe")
                .unwrap();
            thread::sleep(Duration::from_millis(10));
            peer.write_all(b"fore").unwrap();
        });
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "multi-read").unwrap();
        let result = read_http_response(&mut client, 6, &deadline);
        writer.join().unwrap();

        assert_eq!(result.unwrap(), b"before");
    }

    #[test]
    fn socket_deadline_rejects_wire_overflow_at_the_sentinel() {
        let (mut client, mut peer) = connected_streams();
        let writer = thread::spawn(move || {
            let bytes = vec![b'x'; RESPONSE_HEADER_LIMIT + 1];
            peer.write_all(&bytes).unwrap();
        });
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "wire overflow").unwrap();
        let error = read_http_response(&mut client, 0, &deadline).unwrap_err();
        writer.join().unwrap();

        assert!(error.to_string().contains("bounded wire limit"));
    }

    #[test]
    fn socket_deadline_stops_a_slow_drip_at_the_absolute_deadline() {
        let (mut client, mut peer) = connected_streams();
        let writer = thread::spawn(move || {
            let _ = peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\na");
            for byte in [b'b', b'c', b'd'] {
                thread::sleep(Duration::from_millis(20));
                if peer.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_millis(50), "slow drip").unwrap();
        let result = read_http_response(&mut client, 4, &deadline);
        writer.join().unwrap();
        let error = result.unwrap_err();

        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(error.to_string().contains("slow drip"));
    }

    #[test]
    fn socket_deadline_attributes_constructor_and_state_errors() {
        let cancelled = AtomicBool::new(false);
        for (timeout, operation) in [
            (Duration::ZERO, "zero deadline"),
            (Duration::MAX, "overflow deadline"),
        ] {
            let error = SocketDeadline::after(&cancelled, timeout, operation)
                .err()
                .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains(operation));
        }

        let timeout =
            SocketDeadline::after(&cancelled, Duration::from_millis(1), "labelled timeout")
                .unwrap();
        thread::sleep(Duration::from_millis(5));
        let error = timeout.check_state().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("labelled timeout"));

        let cancelled = AtomicBool::new(true);
        let cancellation =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "labelled cancellation")
                .unwrap();
        let error = cancellation.check_state().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(error.to_string().contains("labelled cancellation"));
    }

    #[test]
    fn socket_deadline_observes_cancellation_during_a_blocked_read() {
        let (client, peer) = connected_streams();
        let (peer_release_send, peer_release_receive) = mpsc::sync_channel(1);
        let holder = thread::spawn(move || {
            let release = peer_release_receive.recv_timeout(Duration::from_millis(500));
            drop(peer);

            release
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        let reader_cancelled = Arc::clone(&cancelled);
        let (ready_send, ready_receive) = mpsc::sync_channel(1);
        let (timeout_send, timeout_receive) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let deadline =
                SocketDeadline::after(&reader_cancelled, Duration::from_secs(1), "blocked read")
                    .unwrap()
                    .with_read_timeout_observer(timeout_send);
            let mut client = client;
            let mut byte = [0];
            let read_started_at = Instant::now();
            let _ = ready_send.try_send(read_started_at);
            let result = deadline.read(&mut client, &mut byte);

            (result, Instant::now())
        });
        let reader_ready = ready_receive.recv_timeout(Duration::from_millis(250));
        let timeout_observation = if reader_ready.is_ok() {
            timeout_receive.recv_timeout(Duration::from_millis(250))
        } else {
            Err(mpsc::RecvTimeoutError::Disconnected)
        };
        let timeout_observed_at = Instant::now();
        let signalled_at = Instant::now();
        cancelled.store(true, Ordering::SeqCst);
        let reader_result = reader.join();
        let release_sent = peer_release_send.try_send(());
        let holder_result = holder.join();
        let read_started_at = reader_ready.unwrap();
        let (result, completed_at) = reader_result.unwrap();
        let peer_release = holder_result.unwrap();
        let error = result.unwrap_err();

        assert_eq!(RAW_IO_POLL, Duration::from_millis(25));
        let timeout_observation = timeout_observation.unwrap();
        assert!(timeout_observation.attempt.get() >= 1);
        assert!(matches!(
            timeout_observation.error_kind,
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert!(timeout_observed_at >= read_started_at);
        assert!(timeout_observed_at.saturating_duration_since(read_started_at) <= RAW_IO_POLL * 4);
        assert!(signalled_at >= read_started_at);
        assert!(completed_at.saturating_duration_since(signalled_at) <= RAW_IO_POLL * 4);
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(error.to_string(), "blocked read cancelled");
        assert!(release_sent.is_ok());
        assert!(peer_release.is_ok());
    }

    #[test]
    fn readiness_notification_is_nonblocking_after_receiver_disconnects() {
        let (ready_send, ready_receive) = mpsc::sync_channel(1);
        drop(ready_receive);

        assert!(matches!(
            ready_send.try_send(Instant::now()),
            Err(mpsc::TrySendError::Disconnected(_))
        ));
    }

    #[test]
    fn socket_deadline_stops_a_stalled_write() {
        let (mut client, peer) = connected_streams();
        SockRef::from(&client).set_send_buffer_size(1024).unwrap();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(peer);
        });
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_millis(60), "stalled write").unwrap();
        let bytes = vec![b'x'; 16 * 1024 * 1024];
        let result = deadline.write_all(&mut client, &bytes);
        holder.join().unwrap();

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn marker_reader_handles_split_markers_eof_and_limits() {
        let (mut client, mut peer) = connected_streams();
        let writer = thread::spawn(move || {
            peer.write_all(b"HTTP/1.1 200 OK\r\n\r\ndata: fi").unwrap();
            thread::sleep(Duration::from_millis(10));
            peer.write_all(b"rst\n\n").unwrap();
        });
        let cancelled = AtomicBool::new(false);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "split marker").unwrap();
        let observed = read_until_marker(&mut client, b"data: first\n\n", 1024, &deadline);
        writer.join().unwrap();
        assert!(observed.unwrap().ends_with(b"data: first\n\n"));

        let (mut client, peer) = connected_streams();
        drop(peer);
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "marker EOF").unwrap();
        let error = read_until_marker(&mut client, b"event", 16, &deadline).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );

        let (mut client, mut peer) = connected_streams();
        let writer = thread::spawn(move || peer.write_all(b"12345").unwrap());
        let deadline =
            SocketDeadline::after(&cancelled, Duration::from_secs(1), "marker limit").unwrap();
        let error = read_until_marker(&mut client, b"event", 4, &deadline).unwrap_err();
        writer.join().unwrap();
        assert!(error.to_string().contains("wire limit"));
    }

    #[test]
    #[ignore = "requires Docker"]
    fn foreign_container_matching_the_name_pattern_is_preserved() {
        let name = format!("ripht-nginx-proof-{}-1", std::process::id());
        let output = Command::new("docker")
            .args([
                "create",
                "--pull",
                "never",
                "--name",
                &name,
                "--label",
                &format!("{OWNER_LABEL}=foreign"),
                DEFAULT_IMAGE,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let id = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let mut fixture = ContainerGuard {
            ownership: ContainerOwnership::Exact { id: id.clone() },
        };
        let mut guard = ContainerGuard {
            ownership: ContainerOwnership::Pending {
                token: owner_token().unwrap(),
                cid_dir: tempfile::tempdir().unwrap(),
            },
        };
        guard.cleanup_pending(false).unwrap();
        assert!(
            Command::new("docker")
                .args(["container", "inspect", &id])
                .output()
                .unwrap()
                .status
                .success()
        );
        fixture.remove().unwrap();
    }

    #[test]
    #[ignore = "requires Docker"]
    fn matching_ambiguous_pending_container_is_removed() {
        let token = owner_token().unwrap();
        let cid_dir = tempfile::tempdir().unwrap();
        let cidfile = cid_dir.path().join("container.cid");
        let output = Command::new("docker")
            .args(["create", "--pull", "never", "--cidfile"])
            .arg(&cidfile)
            .args(["--label", &format!("{OWNER_LABEL}={token}"), DEFAULT_IMAGE])
            .output()
            .unwrap();
        assert!(output.status.success());
        let id = fs::read_to_string(&cidfile).unwrap().trim().to_owned();
        fs::remove_file(&cidfile).unwrap();
        let mut guard = ContainerGuard {
            ownership: ContainerOwnership::Pending { token, cid_dir },
        };
        guard.cleanup_pending(true).unwrap();
        assert!(
            !Command::new("docker")
                .args(["container", "inspect", &id])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    fn request_done(request_id: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::RequestDone {
            request_id,
            identity: WorkerIdentity::new(
                0,
                NonZeroU64::new(1).unwrap(),
                NonZeroU32::new(123).unwrap(),
            ),
            report: WorkerExecutionReport::success(200),
            shutdown: None,
        }
    }

    fn client_closed_report(
        update: impl FnOnce(&mut WorkerExecutionReport),
    ) -> WorkerResponseFrame {
        let mut frame = request_done(8);
        let WorkerResponseFrame::RequestDone { report, .. } = &mut frame else {
            unreachable!()
        };
        report.client_closed = true;
        update(report);
        frame
    }
}
