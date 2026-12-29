//! Implementation of `ripht doctor` and `ripht doctor --cargo`.

use std::borrow::Cow;
use std::error::Error;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::{Duration, Instant};

use ripht::advanced::serve::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};
use ripht::extension::RegisteredExtensions;
use ripht::host::{FactReceiveError, FactSubscriber, HostFact, RequestCompletion};
use ripht::runtime::RuntimeProfile;
use ripht::{Config, HostControl, PhpBuild, ShutdownRequest};
use ripht::{ServeError, ServeErrorKind};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::doctor_builds::{self, DoctorBuilds};
use super::redirected_stdout::RedirectedStdout;
use super::{
    application_problem, application_resolver_config, application_server, composer_problem,
    elapsed_millis, ensure_child_autoload, ensure_child_ini_fits, host_pool_config, load_build,
    load_current_build, profile_message, resolve_config, resolver_problem, serve_problem,
    unknown_variable_warning, unknown_variables,
};
use crate::handoff::LeasedBuild;
use crate::locations::{home_problem, served_store_path, settings_problem};
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, is_env_enabled};
use crate::{DoctorArgs, JsonAlreadyRendered, composer, emit_json_response, render_problem};

const APPLICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the test server has to stop, and once more after a second request.
const PROBE_STOP_LIMIT: Duration = Duration::from_secs(5);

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
enum ProbeCleanup {
    Prompt,
    /// Only after the second request to stop.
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
    /// Environment variables that start like a setting and set none.
    unknown_variables: Vec<Cow<'a, str>>,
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
    /// How the test server stopped. A slow stop says nothing about the
    /// application, so it never changes `outcome`.
    cleanup: Option<ProbeCleanup>,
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
    problem: Box<Problem>,
    observed_status: Option<u16>,
    report_status: Option<u16>,
}

impl ProbeFailure {
    fn new(phase: ProbePhase, message: impl Into<Cow<'static, str>>) -> Self {
        let problem = Problem::reported(CliProblemCode::DoctorFailed, message);
        Self::from_problem(phase, problem)
    }

    fn from_problem(phase: ProbePhase, problem: Problem) -> Self {
        Self {
            phase,
            problem: Box::new(problem),
            observed_status: None,
            report_status: None,
        }
    }

    fn with_statuses(mut self, observed_status: Option<u16>, report_status: Option<u16>) -> Self {
        self.observed_status = observed_status;
        self.report_status = report_status;
        self
    }
}

fn ensure_probe_path(path: &str) -> Result<(), Box<Problem>> {
    let is_sent_as_written =
        |byte: u8| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#' | b'\\');
    if !path.starts_with('/') || !path.bytes().all(is_sent_as_written) {
        return Err(Box::new(Problem::reported(
            CliProblemCode::ProbePathInvalid,
            "--probe-path needs a path that starts with /, without a query string. Write spaces and other special characters as in a URL, such as %20.",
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
        render_problem(args.json, CommandName::Doctor, Some(phase), problem)
    };
    let app = args.app.canonicalize().map_err(|error| {
        failed(
            ProblemPhase::Application,
            application_problem(&args.app, &error),
        )
    })?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| failed(ProblemPhase::Config, settings_problem(error.as_ref())))?;
    let unknown_variables = unknown_variables(&config);
    if !args.json {
        for variable in &unknown_variables {
            let _ = writeln!(
                io::stderr().lock(),
                "Warning: {}",
                unknown_variable_warning(variable)
            );
        }
    }
    let bundle = match build {
        Some(build) => load_build(build.store(), build.build_id(), &config),
        None => {
            let store = served_store_path(&config)
                .map_err(|error| failed(ProblemPhase::Config, home_problem(&error)))?;
            load_current_build(&store, &config)
        }
    }
    .map_err(|error| failed(ProblemPhase::Build, *error))?;
    ensure_probe_path(&args.probe_path).map_err(|error| failed(ProblemPhase::ProbePath, *error))?;
    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())
            .map_err(|error| failed(ProblemPhase::Resolver, *error))?;
    if let Some(entry) = &args.child_entry {
        ensure_child_autoload(&app, entry)
            .map_err(|error| failed(ProblemPhase::Application, *error))?;
    }
    let builds = DoctorBuilds::inspect(&config, &bundle, build);
    let composer = composer::check_blocking(&app, &bundle, args.composer.as_deref(), args.dev);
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
    let probe_error = probe.as_ref().err().map(|error| error.problem.to_string());
    let probe_error = probe_error.as_deref();
    let worker_error = probe_error.filter(|_| {
        matches!(
            &probe,
            Err(error) if matches!(
                error.phase,
                ProbePhase::WorkerCommand | ProbePhase::WorkerStartup
            )
        )
    });
    let healthy = builds.disagreement().is_none() && composer.is_satisfied() && probe.is_ok();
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
            cleanup: Some(outcome.cleanup),
            cleanup_ms: Some(elapsed_millis(outcome.cleanup_time)),
        },
        Err(error) => ApplicationProbeReport {
            path: args.probe_path.as_str(),
            outcome: ProbeOutcomeKind::Failed,
            status: None,
            phase: Some(error.phase),
            observed_status: error.observed_status,
            report_status: error.report_status,
            error: probe_error,
            cleanup: None,
            cleanup_ms: None,
        },
    };
    let delayed_cleanup = match &probe {
        Ok(ProbeOutcome {
            cleanup: ProbeCleanup::Delayed,
            cleanup_time,
            ..
        }) => Some(*cleanup_time),
        _ => None,
    };
    let data = DoctorReport {
        builds: &builds,
        profile: bundle.metadata(),
        composer: &composer,
        worker_startup,
        worker_error,
        application_probe,
        unknown_variables,
    };
    let failure = if !composer.is_satisfied() {
        Some(composer_problem(&composer, &app, true).with_code(CliProblemCode::DoctorFailed))
    } else if let Err(ProbeFailure { problem, .. }) = probe {
        let message = format!("Ripht could not finish the application check. {problem}");
        Some(problem.saying(message))
    } else {
        builds
            .disagreement()
            .map(|message| Problem::reported(CliProblemCode::DoctorFailed, message))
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
            if let Some(cleanup_time) = delayed_cleanup {
                writeln!(
                    stdout,
                    "Warning: PHP needed {:.1} seconds to stop after the test request.",
                    cleanup_time.as_secs_f64()
                )?;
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
        ProbeFailure::from_problem(ProbePhase::Resolver, resolver_problem(&error, app_config))
    })?;
    let plan = resolver.resolve(&ServeRequest::get(probe_path));
    if !matches!(
        plan,
        ServePlan::PhpFrontController(_) | ServePlan::PhpScriptFile(_)
    ) {
        return Err(ProbeFailure::new(
            ProbePhase::Resolver,
            format!("GET {probe_path} does not run a PHP file."),
        ));
    }

    let config = host_pool_config(NonZeroU32::MIN).map_err(|error| {
        ProbeFailure::from_problem(
            ProbePhase::WorkerCommand,
            Problem::reported(
                CliProblemCode::DoctorFailed,
                "Ripht could not prepare the PHP test process.",
            )
            .debug(error),
        )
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
        server = server.child_entry(entry);
        ensure_child_ini_fits(&server, build, app_config, bundle)
            .map_err(|problem| ProbeFailure::from_problem(ProbePhase::WorkerCommand, *problem))?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProbeFailure::new(
                ProbePhase::WorkerCommand,
                format!("Ripht couldn't start the application check. [os] {error}"),
            )
        })?;
    let _stdout = RedirectedStdout::new().map_err(|error| {
        ProbeFailure::new(
            ProbePhase::WorkerCommand,
            format!("Ripht could not start the application check. [os] {error}"),
        )
    })?;
    runtime.block_on(async move {
        let server = server
            .start()
            .await
            .map_err(|error| probe_startup_failure(error, app_config, bundle))?;
        let control = server.control();
        let mut facts = control.subscribe_facts();
        let operation = execute_probe_request(server.local_address(), probe_path, &mut facts).await;

        // This also ends the processes that the application's PHP started.
        let stopped = stop_probe_server(&control).await;

        match (operation, stopped) {
            (Ok(http_status), Ok((cleanup, cleanup_time))) => Ok(ProbeOutcome {
                http_status,
                cleanup,
                cleanup_time,
            }),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(error)) => Err(ProbeFailure::new(ProbePhase::Cleanup, error)),
            (Err(mut operation), Err(error)) => {
                let message = format!("{}; {error}", operation.problem);
                operation.problem = Box::new(operation.problem.saying(message));
                Err(operation)
            }
        }
    })
}

fn probe_startup_failure(error: ServeError, config: &Config, bundle: &PhpBuild) -> ProbeFailure {
    let phase = if error.kind() == ServeErrorKind::PhpVersionMismatch {
        ProbePhase::PhpVersion
    } else if error.kind().is_worker_command_failure() {
        ProbePhase::WorkerCommand
    } else {
        ProbePhase::WorkerStartup
    };
    ProbeFailure::from_problem(phase, serve_problem(&error, config, bundle))
}

/// Sends the probe request over loopback and checks the host's completion fact
/// against the HTTP status the client saw.
async fn execute_probe_request(
    address: SocketAddr,
    probe_path: &str,
    facts: &mut FactSubscriber,
) -> Result<u16, ProbeFailure> {
    let http_status = timeout(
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

    let completion = timeout(APPLICATION_PROBE_TIMEOUT, request_completion(facts))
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
/// test server receives.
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

/// Stops the test server with every worker, and asks a second time when that
/// takes too long. Returns how long it took.
async fn stop_probe_server(control: &HostControl) -> Result<(ProbeCleanup, Duration), String> {
    let started = Instant::now();
    let stop = |reason: &str| ShutdownRequest::forced(Some(reason.to_owned()));

    let mut cleanup = ProbeCleanup::Prompt;
    let mut stopped = timeout(
        PROBE_STOP_LIMIT,
        control.shutdown(stop("ripht doctor is done")),
    )
    .await
    .map(|outcome| outcome.map(drop).map_err(|error| error.to_string()));
    if stopped.is_err() {
        cleanup = ProbeCleanup::Delayed;
        let _ = control
            .request_shutdown(stop("ripht doctor waited too long"))
            .await;
        stopped = timeout(PROBE_STOP_LIMIT, control.wait_stopped())
            .await
            .map(|outcome| outcome.map(drop).map_err(|error| error.to_string()));
    }
    match stopped {
        Ok(Ok(())) => Ok((cleanup, started.elapsed())),
        Ok(Err(error)) => Err(format!(
            "PHP could not be stopped after the test request: {error}"
        )),
        Err(_) => Err(format!(
            "PHP did not stop within {} seconds after the test request.",
            2 * PROBE_STOP_LIMIT.as_secs()
        )),
    }
}

#[derive(Clone, Copy, Debug)]
struct ProbeOutcome {
    http_status: u16,
    cleanup: ProbeCleanup,
    cleanup_time: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ripht::advanced::runtime::RuntimeError;
    use ripht::advanced::serve::{ServeRequest, ServeResolver};

    #[derive(Debug)]
    struct Wrapped(RuntimeError);

    impl std::fmt::Display for Wrapped {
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
