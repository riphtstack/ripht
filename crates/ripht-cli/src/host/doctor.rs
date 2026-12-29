//! Implementation of `ripht doctor` and `ripht doctor --cargo`.

use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use ripht::advanced::serve::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};
use ripht::extension::RegisteredExtensions;
use ripht::host::{FactReceiveError, FactSubscriber, HostFact, RequestCompletion};
use ripht::runtime::RuntimeProfile;
use ripht::{Config, HostControl, PhpBuild, ShutdownOutcome, ShutdownRequest};
use ripht::{ServeError, ServeErrorKind};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::doctor_builds::{self, DoctorBuilds};
use super::{
    application_problem, application_resolver_config, application_server, composer_problem,
    elapsed_millis, ensure_child_autoload, ensure_child_ini_fits, host_pool_config,
    load_current_build, load_leased_build, profile_message, resolve_config, serve_problem,
};
use crate::handoff::LeasedBuild;
use crate::locations::{home_problem, served_store_path, settings_problem};
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, is_env_enabled};
use crate::{DoctorArgs, JsonAlreadyRendered, composer, emit_json_response, render_problem};

const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-window deadline for retiring the probe's own scratch host.
const PROBE_CLEANUP_WATCHDOG: Duration = Duration::from_secs(5);
/// Total cleanup windows allowed before reporting a probe cleanup failure.
const PROBE_CLEANUP_WINDOWS: u32 = 2;
const PROBE_CLEANUP_BUDGET: Duration =
    match PROBE_CLEANUP_WATCHDOG.checked_mul(PROBE_CLEANUP_WINDOWS) {
        Some(budget) => budget,
        None => PROBE_CLEANUP_WATCHDOG,
    };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkerStartupStatus {
    Ok,
    Failed,
    NotRun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProbeOutcomeKind {
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProbeCleanupKind {
    Prompt,
    Delayed,
}

#[derive(Debug, Serialize)]
struct DoctorReport<'a> {
    builds: &'a DoctorBuilds,
    profile: &'a RuntimeProfile,
    composer: &'a composer::ComposerReport,
    worker_startup: WorkerStartupStatus,
    worker_error: Option<&'a str>,
    application_probe: ApplicationProbeReport<'a>,
}

#[derive(Debug, Serialize)]
struct ApplicationProbeReport<'a> {
    path: &'a str,
    outcome: ProbeOutcomeKind,
    status: Option<u16>,
    phase: Option<ProbePhase>,
    observed_status: Option<u16>,
    report_status: Option<u16>,
    error: Option<&'a str>,
    /// How the probe's own scratch host was retired. Reported beside the
    /// verdict rather than folded into it: teardown latency is not a statement
    /// about the application under test.
    cleanup: Option<ProbeCleanupKind>,
    cleanup_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProbePhase {
    PhpVersion,
    Resolver,
    WorkerCommand,
    WorkerStartup,
    Request,
    Response,
    Cleanup,
}

#[derive(Debug)]
struct ProbeFailure {
    phase: ProbePhase,
    message: String,
    observed_status: Option<u16>,
    report_status: Option<u16>,
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ProbeFailure {}

impl ProbeFailure {
    fn new(phase: ProbePhase, message: impl Into<String>) -> Self {
        Self {
            phase,
            message: message.into(),
            observed_status: None,
            report_status: None,
        }
    }

    fn with_statuses(mut self, observed_status: Option<u16>, report_status: Option<u16>) -> Self {
        self.observed_status = observed_status;
        self.report_status = report_status;
        self
    }

    fn debug(mut self, error: impl Display) -> Self {
        if is_env_enabled("RIPHT_DEBUG") {
            self.message.push_str(&format!(" {error}"));
        }
        self
    }
}

fn ensure_probe_path(path: &str) -> Result<(), Box<Problem>> {
    if !path.starts_with('/') || path.contains(['?', '\\']) {
        return Err(Box::new(Problem::reported(
            CliProblemCode::ProbePathInvalid,
            "Use a path starting with / and omit the query string in --probe-path.",
        )));
    }
    Ok(())
}

pub(crate) fn run_cargo(args: DoctorArgs) -> Result<(), Box<dyn Error>> {
    doctor_builds::cargo_doctor(args.manifest_path.as_deref(), args.json)
}

pub(crate) fn run(
    args: DoctorArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    build: Option<&LeasedBuild>,
) -> Result<(), Box<dyn Error>> {
    let failed = |phase, problem: Problem| {
        render_problem(
            args.json,
            CommandName::Doctor,
            Some(phase),
            problem.with_code(CliProblemCode::PreflightFailed),
        )
    };
    let app = args.app.canonicalize().map_err(|error| {
        failed(
            ProblemPhase::Application,
            application_problem(&args.app, &error),
        )
    })?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| failed(ProblemPhase::Config, settings_problem(error.as_ref())))?;
    let bundle = match build {
        Some(build) => load_leased_build(build),
        None => {
            let store = served_store_path(&config)
                .map_err(|error| failed(ProblemPhase::Config, home_problem(&error)))?;
            load_current_build(&store)
        }
    }
    .map_err(|error| failed(ProblemPhase::Build, *error))?;
    ensure_probe_path(&args.probe_path).map_err(|error| failed(ProblemPhase::ProbePath, *error))?;
    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())
            .map_err(|error| failed(ProblemPhase::Resolver, *error))?;
    let builds = DoctorBuilds::inspect(&config, config_file, &bundle, build);
    let composer = composer::check(&app, &bundle, args.composer.as_deref(), args.dev);
    let probe = probe_application(ProbeRequest {
        app: &app,
        bundle: &bundle,
        build,
        app_config: &config,
        resolver_config: &resolver_config,
        extensions,
        probe_path: args.probe_path.as_str(),
        child_entry: args.child_entry.as_deref(),
    });
    let worker_error = probe
        .as_ref()
        .err()
        .filter(|error| {
            matches!(
                error.phase,
                ProbePhase::WorkerCommand | ProbePhase::WorkerStartup
            )
        })
        .map(|error| error.message.as_str());
    let application_probe_error = probe.as_ref().err().map(|error| error.message.as_str());
    let healthy = builds.is_healthy() && composer.is_satisfied() && probe.is_ok();
    let worker_startup = match probe.as_ref() {
        Ok(_) => WorkerStartupStatus::Ok,
        Err(error) if matches!(error.phase, ProbePhase::WorkerStartup) => {
            WorkerStartupStatus::Failed
        }
        Err(_) => WorkerStartupStatus::NotRun,
    };
    let application_probe = match &probe {
        Ok(outcome) => ApplicationProbeReport {
            path: args.probe_path.as_str(),
            outcome: ProbeOutcomeKind::Ok,
            status: Some(outcome.http_status),
            phase: None,
            observed_status: None,
            report_status: None,
            error: None,
            cleanup: Some(outcome.cleanup.kind()),
            cleanup_ms: Some(elapsed_millis(outcome.cleanup.elapsed())),
        },
        Err(error) => ApplicationProbeReport {
            path: args.probe_path.as_str(),
            outcome: ProbeOutcomeKind::Failed,
            status: None,
            phase: Some(error.phase),
            observed_status: error.observed_status,
            report_status: error.report_status,
            error: Some(error.message.as_str()),
            cleanup: None,
            cleanup_ms: None,
        },
    };
    let data = DoctorReport {
        builds: &builds,
        profile: bundle.metadata(),
        composer: &composer,
        worker_startup,
        worker_error,
        application_probe,
    };
    let failure = if !composer.is_satisfied() {
        Some(composer_problem(&composer, &app, true).with_code(CliProblemCode::DoctorFailed))
    } else if let Some(error) = application_probe_error {
        Some(Problem::reported(
            CliProblemCode::DoctorFailed,
            format!("Ripht couldn't finish the application check. {error}"),
        ))
    } else if !builds.is_healthy() {
        Some(
            Problem::reported(
                CliProblemCode::DoctorFailed,
                "The PHP build checks did not agree.",
            )
            .next(["ripht", "use"]),
        )
    } else {
        None
    };
    if args.json {
        emit_json_response(
            CommandName::Doctor,
            healthy,
            Some(data),
            failure.as_ref().map(Problem::json),
        )?;
        if !healthy {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if let Some(problem) = failure {
        let _ = writeln!(io::stderr().lock(), "{}", builds.text());
        return Err(Box::new(problem));
    } else {
        crate::write_stdout(|stdout| {
            writeln!(stdout, "{}", builds.text())?;
            writeln!(
                stdout,
                "OK. PHP started and the application answered the test request."
            )?;
            if let Ok(ProbeOutcome {
                cleanup: cleanup @ ProbeCleanup::Delayed(_),
                ..
            }) = probe
            {
                writeln!(stdout, "Warning: {}", cleanup_delay_notice(cleanup))?;
            }
            if is_env_enabled("RIPHT_DEBUG") {
                writeln!(stdout, "{}", profile_message(bundle.metadata()))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

struct ProbeRequest<'a> {
    app: &'a Path,
    bundle: &'a PhpBuild,
    build: Option<&'a LeasedBuild>,
    app_config: &'a Config,
    resolver_config: &'a ResolverConfig,
    extensions: &'a RegisteredExtensions,
    probe_path: &'a str,
    child_entry: Option<&'a str>,
}

fn probe_application(request: ProbeRequest<'_>) -> Result<ProbeOutcome, ProbeFailure> {
    let ProbeRequest {
        app,
        bundle,
        build,
        app_config,
        resolver_config,
        extensions,
        probe_path,
        child_entry,
    } = request;
    let resolver = ServeResolver::new(app, resolver_config).map_err(|error| {
        ProbeFailure::new(
            ProbePhase::Resolver,
            "Check the application's public directory and PHP entry script.",
        )
        .debug(error)
    })?;
    let plan = resolver.resolve(&ServeRequest::get(probe_path));
    if !matches!(
        plan,
        ServePlan::PhpFrontController(_) | ServePlan::PhpScriptFile(_)
    ) {
        return Err(ProbeFailure::new(
            ProbePhase::Resolver,
            format!("GET {probe_path} did not select the configured PHP entry script"),
        ));
    }

    let config = host_pool_config(NonZeroU32::MIN).map_err(|error| {
        ProbeFailure::new(
            ProbePhase::WorkerCommand,
            "Ripht couldn't prepare the PHP test process.",
        )
        .debug(error)
    })?;
    let mut server = application_server(
        app,
        bundle,
        app_config,
        resolver_config.clone(),
        config,
        extensions,
    )
    .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
    if let Some(entry) = child_entry {
        ensure_child_autoload(app, entry)
            .map_err(|problem| ProbeFailure::new(ProbePhase::WorkerCommand, problem.to_string()))?;
        server = server.child_entry(entry);
    }
    ensure_child_ini_fits(
        app,
        &server,
        build,
        bundle.metadata().php_version(),
        child_entry,
    )
    .map_err(|problem| ProbeFailure::new(ProbePhase::WorkerCommand, problem.to_string()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::WorkerCommand,
                format!("Ripht couldn't start the application check. [os] {error}"),
            )
        })?;
    runtime.block_on(async move {
        let server = server
            .start()
            .await
            .map_err(|error| probe_startup_failure(error, bundle.metadata().php_version()))?;
        let control = server.control();
        let mut facts = control.subscribe_facts();
        let operation = execute_probe_request(server.local_address(), probe_path, &mut facts).await;

        // Descendant teardown is deliberately not attempted here. The host's
        // worker lifecycle reads each worker's process tree while the worker is
        // alive and kills what survives it, so the scratch server below inherits
        // that for free. Repeating it here would be a second, divergent
        // forced-stop path in this binary, and it would have to be wrong: a
        // capture needs a live root, and by the time this cleanup runs the
        // worker is already dying.
        let cleanup = cleanup_probe_server(&control).await;

        match (operation, cleanup) {
            (Ok(http_status), Ok(cleanup)) => Ok(ProbeOutcome {
                http_status,
                cleanup,
            }),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(error)) => Err(ProbeFailure {
                phase: ProbePhase::Cleanup,
                message: error,
                observed_status: None,
                report_status: None,
            }),
            (Err(operation), Err(cleanup)) => Err(ProbeFailure {
                phase: operation.phase,
                message: format!("{operation}; {cleanup}"),
                observed_status: operation.observed_status,
                report_status: operation.report_status,
            }),
        }
    })
}

fn probe_startup_failure(error: ServeError, selected: &str) -> ProbeFailure {
    let phase = if error.kind() == ServeErrorKind::PhpVersionMismatch {
        ProbePhase::PhpVersion
    } else if error.kind().is_worker_command_failure() {
        ProbePhase::WorkerCommand
    } else {
        ProbePhase::WorkerStartup
    };
    ProbeFailure::new(phase, serve_problem(&error, selected).to_string())
}

/// Sends the probe request over loopback and checks the host's completion fact
/// against the HTTP status the client saw.
async fn execute_probe_request(
    address: SocketAddr,
    probe_path: &str,
    facts: &mut FactSubscriber,
) -> Result<u16, ProbeFailure> {
    let http_status = tokio::time::timeout(
        APPLICATION_PROBE_TIMEOUT,
        probe_exchange(address, probe_path),
    )
    .await
    .map_err(|_| {
        ProbeFailure::new(
            ProbePhase::Request,
            "application probe timed out before the HTTP response completed",
        )
    })??;

    let completion = tokio::time::timeout(APPLICATION_PROBE_TIMEOUT, request_completion(facts))
        .await
        .map_err(|_| {
            ProbeFailure::new(
                ProbePhase::Response,
                "PHP request completion did not arrive before the deadline",
            )
        })??;
    let Some(report) = completion.php else {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP worker ended before reporting request completion",
        ));
    };

    if !report.succeeded {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP execution did not complete successfully",
        ));
    }
    if report.aborted || report.timed_out {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            "PHP application probe response was aborted or timed out",
        ));
    }
    if !matches!(http_status, 200..=599) {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            format!("application probe returned unsupported status {http_status}"),
        )
        .with_statuses(Some(http_status), Some(report.status_code)));
    }
    if completion.status_code != http_status || report.status_code != http_status {
        return Err(ProbeFailure::new(
            ProbePhase::Response,
            format!(
                "application probe status mismatch: HTTP {http_status}, head {}, report {}",
                completion.status_code, report.status_code
            ),
        )
        .with_statuses(Some(completion.status_code), Some(report.status_code)));
    }

    Ok(http_status)
}

/// One `GET` over a fresh connection, read to its end; returns the status line's code.
async fn probe_exchange(address: SocketAddr, probe_path: &str) -> Result<u16, ProbeFailure> {
    let request_failed = |error: std::io::Error| {
        ProbeFailure::new(
            ProbePhase::Request,
            format!("Ripht couldn't send the test request. [os] {error}"),
        )
    };
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(request_failed)?;
    stream
        .write_all(
            format!("GET {probe_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .map_err(request_failed)?;

    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await.map_err(|error| {
        ProbeFailure::new(
            ProbePhase::Response,
            format!("Ripht couldn't read the test response. [os] {error}"),
        )
    })?;

    reply
        .strip_prefix(b"HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|digits| std::str::from_utf8(digits).ok())
        .and_then(|digits| digits.parse().ok())
        .ok_or_else(|| {
            ProbeFailure::new(
                ProbePhase::Response,
                "application probe response has no HTTP/1.1 status line",
            )
        })
}

/// Waits for the host's completion fact for the probe, the only request the
/// scratch server receives.
async fn request_completion(facts: &mut FactSubscriber) -> Result<RequestCompletion, ProbeFailure> {
    loop {
        match facts.receive().await {
            Ok(HostFact::RequestCompleted(completion)) => return Ok(completion),
            Ok(_) | Err(FactReceiveError::Lagged { .. }) => {}
            Err(_) => {
                return Err(ProbeFailure::new(
                    ProbePhase::Response,
                    "PHP worker ended before reporting request completion",
                ));
            }
        }
    }
}

/// What one watchdog window observed, with the host's own result types already
/// collapsed so the verdict can be decided — and tested — on its own.
enum CleanupWindow {
    Retired,
    Failed(String),
    Expired,
}

/// How the probe's own scratch host was retired.
///
/// Cleanup latency and application health are separate axes. `ripht doctor`
/// answers whether the operator's PHP application is wired correctly; a scratch
/// host that took longer than the first window but still retired every build
/// leaked nothing and proves nothing about the application, so it is a reported
/// fact rather than a verdict.
#[derive(Clone, Copy, Debug)]
enum ProbeCleanup {
    /// Retired inside the first watchdog window.
    Prompt(Duration),
    /// Retired only after the escalated re-request, inside the full budget.
    Delayed(Duration),
}

impl ProbeCleanup {
    fn kind(self) -> ProbeCleanupKind {
        match self {
            Self::Prompt(_) => ProbeCleanupKind::Prompt,
            Self::Delayed(_) => ProbeCleanupKind::Delayed,
        }
    }

    fn elapsed(self) -> Duration {
        match self {
            Self::Prompt(elapsed) | Self::Delayed(elapsed) => elapsed,
        }
    }
}

async fn cleanup_probe_server(control: &HostControl) -> Result<ProbeCleanup, String> {
    let started = tokio::time::Instant::now();
    let forced = ShutdownRequest::forced(Some("runtime doctor probe".to_string()));

    match cleanup_window(PROBE_CLEANUP_WATCHDOG, control.shutdown(forced)).await {
        CleanupWindow::Retired => return Ok(ProbeCleanup::Prompt(started.elapsed())),
        CleanupWindow::Failed(error) => return Err(cleanup_failed(started.elapsed(), &error)),
        CleanupWindow::Expired => {}
    }

    let _ = control
        .request_shutdown(ShutdownRequest::forced(Some(
            "runtime doctor probe watchdog".to_string(),
        )))
        .await;
    let escalated = cleanup_window(PROBE_CLEANUP_WATCHDOG, control.wait_stopped()).await;

    escalated_cleanup_verdict(escalated, started.elapsed())
}

async fn cleanup_window<E: Display>(
    window: Duration,
    shutdown: impl Future<Output = Result<ShutdownOutcome, E>>,
) -> CleanupWindow {
    match tokio::time::timeout(window, shutdown).await {
        Ok(Ok(_)) => CleanupWindow::Retired,
        Ok(Err(error)) => CleanupWindow::Failed(error.to_string()),
        Err(_) => CleanupWindow::Expired,
    }
}

/// Decides the verdict for the escalated second window.
///
/// `Retired` here means the host surrendered every worker inside the budget.
/// That is slow, not broken, and reporting it as an application failure gives
/// `ripht doctor` a nonzero exit for a healthy application.
fn escalated_cleanup_verdict(
    window: CleanupWindow,
    elapsed: Duration,
) -> Result<ProbeCleanup, String> {
    match window {
        CleanupWindow::Retired => Ok(ProbeCleanup::Delayed(elapsed)),
        CleanupWindow::Failed(error) => Err(cleanup_failed(elapsed, &error)),
        CleanupWindow::Expired => Err(cleanup_unfinished()),
    }
}

fn cleanup_failed(elapsed: Duration, error: &str) -> String {
    format!(
        "exact PHP worker cleanup failed after {} of the {}s budget ({PROBE_CLEANUP_WINDOWS} consecutive {}s watchdog windows): {error}",
        format_elapsed(elapsed),
        PROBE_CLEANUP_BUDGET.as_secs(),
        PROBE_CLEANUP_WATCHDOG.as_secs()
    )
}

fn cleanup_unfinished() -> String {
    format!(
        "exact PHP worker cleanup did not finish within the {}s budget ({PROBE_CLEANUP_WINDOWS} consecutive {}s watchdog windows)",
        PROBE_CLEANUP_BUDGET.as_secs(),
        PROBE_CLEANUP_WATCHDOG.as_secs()
    )
}

fn cleanup_delay_notice(cleanup: ProbeCleanup) -> String {
    format!(
        "probe host cleanup finished after {}, past the first {}s watchdog window but inside the {}s budget",
        format_elapsed(cleanup.elapsed()),
        PROBE_CLEANUP_WATCHDOG.as_secs(),
        PROBE_CLEANUP_BUDGET.as_secs()
    )
}

fn format_elapsed(elapsed: Duration) -> String {
    format!("{:.1}s", elapsed.as_secs_f64())
}

#[derive(Clone, Copy, Debug)]
struct ProbeOutcome {
    http_status: u16,
    cleanup: ProbeCleanup,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ripht::advanced::runtime::RuntimeError;
    use ripht::advanced::serve::{ServeRequest, ServeResolver};

    #[derive(Debug)]
    struct Wrapped(RuntimeError);

    impl Display for Wrapped {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("worker startup failed")
        }
    }

    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn only_a_startup_timeout_in_the_chain_is_reported_as_one() {
        assert!(super::super::is_startup_timeout(&Wrapped(
            RuntimeError::StartupTimeout
        )));
        assert!(!super::super::is_startup_timeout(&Wrapped(
            RuntimeError::UnexpectedEof
        )));
    }

    #[test]
    fn escalated_cleanup_completion_is_slow_rather_than_an_application_failure() {
        let elapsed = PROBE_CLEANUP_WATCHDOG + Duration::from_millis(1_200);

        assert!(matches!(
            escalated_cleanup_verdict(CleanupWindow::Retired, elapsed),
            Ok(ProbeCleanup::Delayed(reported)) if reported == elapsed
        ));
    }

    #[test]
    fn escalated_cleanup_that_never_finishes_still_fails() {
        assert!(escalated_cleanup_verdict(CleanupWindow::Expired, PROBE_CLEANUP_BUDGET).is_err());
        assert!(
            escalated_cleanup_verdict(
                CleanupWindow::Failed("worker refused".to_string()),
                PROBE_CLEANUP_BUDGET
            )
            .is_err()
        );
    }

    #[test]
    fn every_cleanup_message_names_the_enforced_budget() {
        let budget = format!("{}s budget", PROBE_CLEANUP_BUDGET.as_secs());
        let messages = [
            cleanup_unfinished(),
            cleanup_failed(PROBE_CLEANUP_BUDGET, "worker refused"),
            cleanup_delay_notice(ProbeCleanup::Delayed(PROBE_CLEANUP_WATCHDOG)),
        ];

        for message in messages {
            assert!(message.contains(&budget), "{message}");
        }
    }

    #[test]
    fn a_served_application_plan_is_never_a_development_server_plan() {
        let directory = tempfile::tempdir().expect("application");
        std::fs::create_dir(directory.path().join("public")).expect("public");
        std::fs::write(directory.path().join("public/index.php"), "<?php").expect("entry");
        let config =
            application_resolver_config(Path::new("public"), Path::new("public/index.php"))
                .expect("resolver config");
        let resolver = ServeResolver::new(directory.path(), &config).expect("resolver");

        let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/missing"))
        else {
            panic!("expected the front controller");
        };
        assert_eq!(plan.development, None);
    }
}
