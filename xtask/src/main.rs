//! Workspace verification and release tooling.

use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io::{self, BufReader, Read},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cargo_metadata::{Message, MetadataCommand, TargetKind};
use clap::{Args, Parser, Subcommand};
use ripht_php_protocol::WorkerResponseFrame;
use serde::Deserialize;

mod nginx_proxy;
mod php_security_floor;
mod prefix_check;
#[cfg(unix)]
mod provider_rebuild;
#[cfg(unix)]
mod release_check;
mod release_package;

use nginx_proxy::NginxProxy;

const DEFAULT_REQUESTS: u64 = 1_000;
const DEFAULT_RIPHT_PORT: u16 = 19_088;
const DEFAULT_PHP_PORT: u16 = 19_089;
const DEFAULT_FINISH_PORT: u16 = 19_090;
const DEFAULT_HOLD_MS: u64 = 100;
const WARMUP_REQUESTS: u64 = 25;
const READINESS_ATTEMPTS: usize = 200;
const READINESS_DELAY: Duration = Duration::from_millis(25);
const MINIMAL_CONSUMER_MANIFEST: &str = "tests/minimal-consumer/Cargo.toml";
const DOCS_CHECK_TARGET_DIR: &str = "target/xtask-docs-check";
const PRODUCTION_PACKAGES: [(&str, &str); 12] = [
    ("ripht", "crates/ripht/Cargo.toml"),
    ("ripht-app", "crates/ripht-app/Cargo.toml"),
    ("ripht-build", "crates/ripht-build/Cargo.toml"),
    ("ripht-cli", "crates/ripht-cli/Cargo.toml"),
    ("ripht-console", "crates/ripht-console/Cargo.toml"),
    ("ripht-php-protocol", "crates/ripht-php-protocol/Cargo.toml"),
    ("ripht-php-ast", "crates/ripht-php-ast/Cargo.toml"),
    (
        "ripht-runtime-manifest",
        "crates/ripht-runtime-manifest/Cargo.toml",
    ),
    ("ripht-php-sapi", "crates/ripht-php-sapi/Cargo.toml"),
    ("ripht-php-worker", "crates/ripht-php-worker/Cargo.toml"),
    ("ripht-host", "crates/ripht-host/Cargo.toml"),
    ("ripht-terminal", "crates/ripht-terminal/Cargo.toml"),
];

type DynResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Parser)]
#[command(about = "Ripht workspace automation")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Refuse a PHP prefix holding GNU libiconv or code for a newer macOS than its target.
    CheckPrefix(prefix_check::CheckPrefix),
    /// Check a packaged release tarball the way its users run it.
    #[cfg(unix)]
    CheckRelease(release_check::CheckRelease),
    /// Validate every production crate from the cohesive workspace root.
    CheckWorkspace,
    /// Prove early HTTP completion while PHP retains its worker lease.
    FinishHttp(FinishHttp),
    /// Prove Ripht lifecycle behavior through an isolated nginx reverse proxy.
    NginxProxy(NginxProxy),
    /// Compare the PHP security floor and pins with PHP's newest releases.
    PhpSecurityFloor(php_security_floor::PhpSecurityFloor),
    /// Package a built `ripht` and its PHP prefix as a release tarball.
    #[cfg(unix)]
    PackageRelease(release_package::PackageRelease),
    /// Package a built Windows `ripht.exe` and its PHP prefix as release zips.
    PackageWindowsRelease(release_package::PackageWindowsRelease),
    /// Rebuild one reviewed Static PHP CLI provider executable.
    #[cfg(unix)]
    RebuildStaticPhpCliProvider(provider_rebuild::RebuildStaticPhpCliProvider),
    /// Exercise and benchmark the real HTTP response-sink path.
    SinkHttpLatency(SinkHttpLatency),
}

#[derive(Debug, Args)]
struct FinishHttp {
    #[arg(long, default_value_t = DEFAULT_FINISH_PORT, value_parser = parse_nonzero_u16)]
    ripht_port: u16,

    /// Use an existing PHP host fixture executable instead of building one.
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

    /// Use an existing PHP host fixture executable instead of building one.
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
        Task::CheckPrefix(args) => prefix_check::run(args),
        #[cfg(unix)]
        Task::CheckRelease(args) => release_check::run(args),
        Task::CheckWorkspace => run_check_workspace(),
        Task::FinishHttp(args) => run_finish_http(args),
        Task::NginxProxy(args) => nginx_proxy::run(args),
        Task::PhpSecurityFloor(args) => php_security_floor::run(args),
        #[cfg(unix)]
        Task::PackageRelease(args) => release_package::run(args),
        Task::PackageWindowsRelease(args) => release_package::run_windows(args),
        #[cfg(unix)]
        Task::RebuildStaticPhpCliProvider(args) => provider_rebuild::run(args),
        Task::SinkHttpLatency(args) => run_sink_http_latency(args),
    }
}

fn run_check_workspace() -> DynResult<()> {
    let workspace = workspace_root()?;
    let mut command = MetadataCommand::new();
    command
        .current_dir(&workspace)
        .no_deps()
        .other_options(vec!["--locked".to_owned(), "--offline".to_owned()]);
    let metadata = command.exec()?;
    let workspace_manifests = metadata
        .workspace_packages()
        .iter()
        .map(|package| (package.name.as_ref(), package.manifest_path.as_std_path()))
        .collect::<Vec<_>>();
    validate_workspace_layout(&workspace, &workspace_manifests)?;

    run_cargo(
        &workspace,
        &[
            "check",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--offline",
        ],
    )?;
    run_minimal_consumer_matrix(&workspace)?;
    run_pure_extension_gates(&workspace)?;
    eprintln!(
        "workspace ok: facade, app, AST, build, CLI, protocol, manifest, SAPI, worker, host, and terminal"
    );
    Ok(())
}

fn validate_workspace_layout(workspace: &Path, manifests: &[(&str, &Path)]) -> DynResult<()> {
    let root_lock = workspace.join("Cargo.lock");
    if !root_lock.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cohesive workspace is missing its root Cargo.lock",
        )
        .into());
    }

    let consumer_manifest = workspace.join(MINIMAL_CONSUMER_MANIFEST);
    let consumer_lock = consumer_manifest
        .parent()
        .expect("minimal consumer manifest has a parent")
        .join("Cargo.lock");
    for path in [&consumer_manifest, &consumer_lock] {
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("independent minimal consumer is missing {}", path.display()),
            )
            .into());
        }
    }

    if manifests
        .iter()
        .any(|(_, manifest)| manifest_path_matches(&manifest.to_string_lossy(), &consumer_manifest))
    {
        return Err(io::Error::other(
            "minimal consumer must be excluded from the cohesive workspace",
        )
        .into());
    }

    for (name, relative_manifest) in PRODUCTION_PACKAGES {
        let expected_manifest = workspace.join(relative_manifest);
        let matches = manifests
            .iter()
            .filter(|(actual_name, actual_manifest)| {
                *actual_name == name
                    && manifest_path_matches(&actual_manifest.to_string_lossy(), &expected_manifest)
            })
            .count();
        if matches != 1 {
            return Err(io::Error::other(format!(
                "workspace must contain exactly one {name} package at {relative_manifest}"
            ))
            .into());
        }

        let nested_lock = expected_manifest
            .parent()
            .expect("production manifest has a parent")
            .join("Cargo.lock");
        if nested_lock.is_file() {
            return Err(io::Error::other(format!(
                "nested lockfile is forbidden: {}",
                nested_lock.display()
            ))
            .into());
        }
    }
    Ok(())
}

fn run_cargo(directory: &Path, args: &[&str]) -> DynResult<()> {
    let status = Command::new("cargo")
        .current_dir(directory)
        .args(args)
        .env("CARGO_TARGET_DIR", directory.join(DOCS_CHECK_TARGET_DIR))
        .env("DOCS_RS", "1")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("cargo {:?} failed with {status}", args)).into())
    }
}

fn run_minimal_consumer_matrix(workspace: &Path) -> DynResult<()> {
    // The consumer resolves from its own lock; the offline checks below need
    // its packages downloaded, not only the workspace's.
    run_cargo(
        workspace,
        &[
            "fetch",
            "--locked",
            "--manifest-path",
            MINIMAL_CONSUMER_MANIFEST,
        ],
    )?;
    let manifest = workspace.join(MINIMAL_CONSUMER_MANIFEST);
    let target = workspace.join(DOCS_CHECK_TARGET_DIR);
    let matrix: &[(&str, &[&str], &[&str])] = &[
        (
            "none",
            &["--no-default-features"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "app",
            &["--no-default-features", "--features", "app"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "ast",
            &["--no-default-features", "--features", "ast"],
            &[
                "ripht-app",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "env",
            &["--no-default-features", "--features", "env"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "run",
            &["--no-default-features", "--features", "run"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "transform",
            &["--no-default-features", "--features", "transform"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "runtime",
            &["--no-default-features", "--features", "runtime"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "extension",
            &["--no-default-features", "--features", "extension"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "process",
            &["--no-default-features", "--features", "process"],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "watch",
            &["--no-default-features", "--features", "watch"],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "terminal",
            &["--no-default-features", "--features", "terminal"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "build-contract",
            &["--no-default-features", "--features", "build-contract"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "runtime-bundle",
            &["--no-default-features", "--features", "runtime-bundle"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "serve",
            &["--no-default-features", "--features", "serve"],
            &["ripht-php-ast"],
        ),
        (
            "native-functions",
            &["--no-default-features", "--features", "native-functions"],
            // `native-functions` carries the PHP-runtime floor, whose process-events
            // natives sit on `ripht-host`'s process layer without its `http` feature.
            // `ripht-php-sapi` depends on `ripht-runtime-manifest`, so this row allows it.
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-worker",
            ],
        ),
        (
            "private-process-events",
            &[
                "--no-default-features",
                "--features",
                "private-process-events",
            ],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "default",
            &[],
            &[
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "build",
            &["--no-default-features", "--features", "build"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "full",
            &["--no-default-features", "--features", "full"],
            &[],
        ),
        (
            "consumer-contract",
            &["--no-default-features", "--features", "consumer-contract"],
            &[],
        ),
    ];

    for &(name, features, forbidden_packages) in matrix {
        let status = Command::new("cargo")
            .current_dir(workspace)
            .args(["check", "--locked", "--offline", "--manifest-path"])
            .arg(&manifest)
            .args(features)
            .env("CARGO_TARGET_DIR", &target)
            .env("DOCS_RS", "1")
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "minimal consumer {name} feature check failed with {status}"
            ))
            .into());
        }

        let mut forbidden_packages = forbidden_packages.to_vec();
        if !matches!(name, "build" | "full" | "runtime-bundle" | "serve") {
            forbidden_packages.push("ripht-build");
        }
        if !matches!(name, "terminal" | "full" | "consumer-contract") {
            forbidden_packages.push("ripht-terminal");
        }
        assert_minimal_consumer_closure(workspace, &manifest, features, &forbidden_packages)?;
    }
    assert_minimal_consumer_full_features(workspace, &manifest)?;

    Ok(())
}

/// Runs the extension registry without a PHP prefix: the pure example, the pure
/// registry test target, then the independent consumer's own tests with only the
/// `extension` feature.
///
/// The registry test target is the only place the `CapabilityNotCompiled` cases
/// (`cfg(not(feature = "serve"))` and `cfg(not(feature = "native-functions"))`)
/// compile and run.
fn run_pure_extension_gates(workspace: &Path) -> DynResult<()> {
    run_cargo(
        workspace,
        &[
            "run",
            "-p",
            "ripht",
            "--example",
            "engine_extension",
            "--no-default-features",
            "--features",
            "extension",
            "--locked",
            "--offline",
        ],
    )?;
    eprintln!("extension example ok: engine_extension ran without a PHP prefix");

    run_cargo(
        workspace,
        &[
            "test",
            "-p",
            "ripht",
            "--no-default-features",
            "--features",
            "extension",
            "--test",
            "engine_extension",
            "--locked",
            "--offline",
            "--",
            "--test-threads=1",
        ],
    )?;
    eprintln!("extension registry tests ok: engine_extension passed with only `extension`");

    run_cargo(
        workspace,
        &[
            "test",
            "--manifest-path",
            MINIMAL_CONSUMER_MANIFEST,
            "--no-default-features",
            "--features",
            "extension",
            "--locked",
            "--offline",
        ],
    )?;
    eprintln!("extension consumer tests ok: minimal consumer passed with only `extension`");

    Ok(())
}

fn assert_minimal_consumer_full_features(workspace: &Path, manifest: &Path) -> DynResult<()> {
    let output = Command::new("cargo")
        .current_dir(workspace)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--offline",
            "--manifest-path",
        ])
        .arg(manifest)
        .args(["--no-default-features", "--features", "full"])
        .env("DOCS_RS", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "minimal consumer full feature metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }

    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| packages.iter().find(|package| package["name"] == "ripht"))
        .ok_or_else(|| io::Error::other("minimal consumer did not resolve ripht"))?;
    let package_id = package["id"]
        .as_str()
        .ok_or_else(|| io::Error::other("resolved ripht package has no identity"))?;
    let features = metadata["resolve"]["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["id"] == package_id))
        .and_then(|node| node["features"].as_array())
        .ok_or_else(|| io::Error::other("resolved ripht package has no feature list"))?;

    for required in [
        "full",
        "app",
        "ast",
        "env",
        "extension",
        "serve",
        "runtime-bundle",
        "build",
        "build-contract",
        "native-functions",
        "run",
        "runtime",
        "process",
        "terminal",
        "transform",
        "watch",
    ] {
        if !features.iter().any(|feature| feature == required) {
            return Err(io::Error::other(format!("ripht full did not enable {required}")).into());
        }
    }

    if features
        .iter()
        .any(|feature| feature == "private-process-events")
    {
        return Err(
            io::Error::other("ripht full unexpectedly enabled private-process-events").into(),
        );
    }

    Ok(())
}

fn assert_minimal_consumer_closure(
    workspace: &Path,
    manifest: &Path,
    features: &[&str],
    forbidden_packages: &[&str],
) -> DynResult<()> {
    if forbidden_packages.is_empty() {
        return Ok(());
    }

    let output = Command::new("cargo")
        .current_dir(workspace)
        .args(["tree", "--locked", "--offline", "--manifest-path"])
        .arg(manifest)
        .args(features)
        // A consumer resolves its library's normal and build dependencies; the
        // consumer test crate's own dev-dependencies never reach it.
        .args(["--edges", "normal,build"])
        .args(["--prefix", "none", "--format", "{p}"])
        .env("DOCS_RS", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "minimal consumer dependency closure failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }

    let tree = String::from_utf8(output.stdout)?;
    for package in forbidden_packages {
        if tree.lines().any(|line| {
            line.split_ascii_whitespace()
                .next()
                .is_some_and(|name| name == *package)
        }) {
            return Err(io::Error::other(format!(
                "minimal consumer unexpectedly resolved {package}"
            ))
            .into());
        }
    }

    Ok(())
}

fn manifest_path_matches(actual: &str, expected: &Path) -> bool {
    let actual = normalize_manifest_path(actual);
    let expected = normalize_manifest_path(&expected.to_string_lossy());
    actual == expected
        || matches!(
            (actual.canonicalize(), expected.canonicalize()),
            (Ok(actual), Ok(expected)) if actual == expected
        )
}

fn normalize_manifest_path(path: &str) -> PathBuf {
    PathBuf::from(path.replace('\\', "/"))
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
        .find(|package| package.name == "ripht-host")
        .map(|package| package.id.repr)
        .ok_or_else(|| io::Error::other("workspace has no ripht-host package"))?;
    let messages = temp.join("cargo-messages.json");
    let stdout = File::create(&messages)?;
    let mut command = Command::new("cargo");
    command
        .current_dir(workspace)
        .args([
            "build",
            "--release",
            "--package",
            "ripht-host",
            "--example",
            "php_host",
            "--message-format=json-render-diagnostics",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout));
    let status = ChildGuard::spawn(&mut command)?.wait_interruptible(cancelled)?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "release PHP host fixture build failed with {status}"
        ))
        .into());
    }
    find_php_host_artifact(&messages, &package_id)
}

fn find_php_host_artifact(messages: &Path, package_id: &str) -> DynResult<PathBuf> {
    let reader = BufReader::new(File::open(messages)?);
    find_executable(reader, package_id, "php_host", &TargetKind::Example)?.ok_or_else(|| {
        io::Error::other("Cargo did not report the PHP host fixture executable").into()
    })
}

/// Finds the executable Cargo reported for one target in a `--message-format=json*` stream.
fn find_executable(
    messages: impl io::BufRead,
    package_id: &str,
    target: &str,
    kind: &TargetKind,
) -> DynResult<Option<PathBuf>> {
    for message in Message::parse_stream(messages) {
        let Message::CompilerArtifact(artifact) = message? else {
            continue;
        };
        if artifact.package_id.repr == package_id
            && artifact.target.name == target
            && artifact.target.kind.contains(kind)
            && let Some(executable) = artifact.executable
        {
            return Ok(Some(executable.into_std_path_buf()));
        }
    }
    Ok(None)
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
    use ripht_php_protocol::{
        ShutdownRelay, WorkerAbortReason, WorkerExecutionReport, WorkerIdentity,
    };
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

    fn workspace_layout(root: &Path) -> Vec<(&'static str, PathBuf)> {
        fs::write(root.join("Cargo.lock"), b"").unwrap();

        let consumer = root.join("tests/minimal-consumer");
        fs::create_dir_all(&consumer).unwrap();
        fs::write(consumer.join("Cargo.toml"), b"[workspace]\n").unwrap();
        fs::write(consumer.join("Cargo.lock"), b"").unwrap();

        PRODUCTION_PACKAGES
            .iter()
            .map(|(name, relative)| {
                let manifest = root.join(relative);
                fs::create_dir_all(manifest.parent().unwrap()).unwrap();
                fs::write(&manifest, b"[package]\n").unwrap();
                (*name, manifest)
            })
            .collect()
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
    fn finish_cli_rejects_zero_values() {
        for arguments in [
            ["xtask", "finish-http", "--ripht-port", "0"],
            ["xtask", "finish-http", "--hold-ms", "0"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn workspace_manifest_paths_normalize_windows_separators() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("ripht-php-worker").join("Cargo.toml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, b"[package]\n").unwrap();

        let windows_path = manifest.to_string_lossy().replace('/', "\\");
        assert!(manifest_path_matches(&windows_path, &manifest));
    }

    #[test]
    fn workspace_manifest_paths_reject_other_manifests() {
        let temp = tempfile::tempdir().unwrap();
        let expected = temp.path().join("ripht-php-worker").join("Cargo.toml");
        let other = temp.path().join("ripht-php-sapi").join("Cargo.toml");
        fs::create_dir_all(expected.parent().unwrap()).unwrap();
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&expected, b"[package]\n").unwrap();
        fs::write(&other, b"[package]\n").unwrap();

        assert!(!manifest_path_matches(other.to_str().unwrap(), &expected));
    }

    #[test]
    fn workspace_manifest_paths_reject_two_missing_paths() {
        let temp = tempfile::tempdir().unwrap();
        let expected = temp.path().join("missing-a/Cargo.toml");
        let other = temp.path().join("missing-b/Cargo.toml");

        assert!(!manifest_path_matches(other.to_str().unwrap(), &expected));
    }

    #[test]
    fn workspace_layout_requires_all_production_packages() {
        let temp = tempfile::tempdir().unwrap();
        let manifests = workspace_layout(temp.path());
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        validate_workspace_layout(temp.path(), &borrowed).unwrap();
        let error =
            validate_workspace_layout(temp.path(), &borrowed[..borrowed.len() - 1]).unwrap_err();
        assert!(error.to_string().contains("ripht-terminal"));
    }

    #[test]
    fn workspace_layout_rejects_nested_lockfiles() {
        let temp = tempfile::tempdir().unwrap();
        let manifests = workspace_layout(temp.path());
        fs::write(manifests[2].1.parent().unwrap().join("Cargo.lock"), b"").unwrap();
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        let error = validate_workspace_layout(temp.path(), &borrowed).unwrap_err();
        assert!(error.to_string().contains("nested lockfile is forbidden"));
    }

    #[test]
    fn workspace_layout_rejects_minimal_consumer_membership() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifests = workspace_layout(temp.path());
        manifests.push((
            "ripht-minimal-consumer",
            temp.path().join(MINIMAL_CONSUMER_MANIFEST),
        ));
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        let error = validate_workspace_layout(temp.path(), &borrowed).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("minimal consumer must be excluded")
        );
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
            source: Some("test-worker".to_owned()),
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
            source: Some("test-worker".to_owned()),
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
    fn cargo_artifact_selection_uses_the_php_host_example() {
        const PACKAGE_ID: &str = "path+file:///tmp#ripht-host@0.1.0";
        let mut messages = NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut messages,
            br#"{"reason":"compiler-artifact","package_id":"path+file:///tmp#wrong@0.1.0","manifest_path":"/tmp/wrong/Cargo.toml","target":{"kind":["example"],"crate_types":["bin"],"name":"sink-http","src_path":"/tmp/wrong/sink-http.rs","edition":"2024","doc":false,"doctest":false,"test":false},"profile":{"opt_level":"3","debuginfo":0,"debug_assertions":false,"overflow_checks":false,"test":false},"features":[],"filenames":["/tmp/wrong/sink-http"],"executable":"/tmp/wrong/sink-http","fresh":false}
{"reason":"compiler-artifact","package_id":"path+file:///tmp#ripht-host@0.1.0","manifest_path":"/tmp/Cargo.toml","target":{"kind":["example"],"crate_types":["bin"],"name":"php_host","src_path":"/tmp/php_host.rs","edition":"2024","doc":false,"doctest":false,"test":false},"profile":{"opt_level":"3","debuginfo":0,"debug_assertions":false,"overflow_checks":false,"test":false},"features":[],"filenames":["/tmp/php_host"],"executable":"/tmp/php_host","fresh":false}
"#,
        )
        .unwrap();
        assert_eq!(
            find_php_host_artifact(messages.path(), PACKAGE_ID).unwrap(),
            PathBuf::from("/tmp/php_host")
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
        assert!(validate_binary(PathBuf::from("missing-php-host-binary")).is_err());
    }
}
