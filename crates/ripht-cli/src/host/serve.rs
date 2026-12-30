//! Implementation of `ripht serve`.

use std::error::Error;
use std::fmt;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ripht::advanced::extension::SignalStop;
use ripht::advanced::serve::{ServerSignal, ServerSignals, StopSignal};
use ripht::extension::RegisteredExtensions;
use ripht::process::ObservedSignal;
use ripht::{HostControl, RollRequest, ServeError, ServeErrorKind, ShutdownRequest, TracePatterns};
use tracing_subscriber::EnvFilter;

use super::request_log;
use super::stderr_log::StderrLog;
use super::{
    application_problem, application_resolver_config, application_server, composer_problem,
    elapsed_millis, ensure_child_autoload, ensure_child_ini_fits, host_pool_config, load_build,
    load_current_build, resolve_config, serve_problem, unknown_variable_warning, unknown_variables,
};
use crate::handoff::LeasedBuild;
use crate::locations::{home_problem, served_store_path, settings_problem};
use crate::problem::{CliProblemCode, Problem, Source};
use crate::{LogFormat, ServeArgs, composer};

#[derive(Debug)]
pub(crate) struct ServeErrorRendered;

impl std::fmt::Display for ServeErrorRendered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("serve error was emitted through the configured logger")
    }
}

impl Error for ServeErrorRendered {}

/// What to log: `--log-level`, else `RUST_LOG`, else `info`.
fn log_filter(log_level: Option<&str>) -> Result<EnvFilter, Box<Problem>> {
    let filter = match (log_level, std::env::var("RUST_LOG")) {
        (Some(level), _) => EnvFilter::try_new(level).map_err(|error| error.to_string()),
        (None, Ok(level)) => EnvFilter::try_new(level).map_err(|error| error.to_string()),
        (None, Err(std::env::VarError::NotPresent)) => Ok(EnvFilter::new("info")),
        (None, Err(error)) => Err(error.to_string()),
    };
    filter.map_err(|error| Box::new(logging_problem(error)))
}

fn logging_problem(error: impl fmt::Display) -> Problem {
    Problem::reported(
        CliProblemCode::LoggingInvalid,
        "Check --log-level or RUST_LOG.",
    )
    .external(Source::Ripht, error)
}

fn init_logging(log_format: LogFormat, filter: EnvFilter) -> Result<StderrLog, Box<dyn Error>> {
    let stderr_is_terminal = std::io::stderr().is_terminal();
    let format = resolve_log_format(log_format, stderr_is_terminal);

    let log = StderrLog::start()?;
    // The subscriber reports its own errors with `eprintln!`, which waits for
    // whatever reads stderr.
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(log.lines())
        .log_internal_errors(false);

    match format {
        LogFormat::Auto => unreachable!("auto log format is resolved before subscriber setup"),
        LogFormat::Compact => subscriber
            .with_ansi(stderr_is_terminal)
            .compact()
            .try_init()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        LogFormat::Json => subscriber
            .with_ansi(false)
            .json()
            .flatten_event(true)
            .with_current_span(false)
            .with_span_list(false)
            .try_init()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
    }

    Ok(log)
}

fn resolve_log_format(format: LogFormat, stderr_is_terminal: bool) -> LogFormat {
    match format {
        LogFormat::Auto if stderr_is_terminal => LogFormat::Compact,
        LogFormat::Auto => LogFormat::Json,
        format => format,
    }
}

pub(crate) fn run(
    args: ServeArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    build: Option<&LeasedBuild>,
) -> Result<ExitCode, Box<dyn Error>> {
    let filter = match log_filter(args.log_level.as_deref()) {
        Ok(filter) => filter,
        Err(problem) => return Err(log_failed_start(&args, *problem)),
    };
    let _log = init_logging(args.log_format, filter).map_err(logging_problem)?;

    match run_serve(args, config_file, extensions, build) {
        Ok(None) => Ok(ExitCode::SUCCESS),
        #[cfg(unix)]
        Ok(Some(stop)) => Err(Box::new(crate::run::SignalExit(stop))),
        // Interrupted while its workers started: Windows has no signal to end by.
        #[cfg(windows)]
        Ok(Some(_)) => Ok(ExitCode::SUCCESS),
        Err(error) => Err(log_failure(error)),
    }
}

/// Logs `problem`, which came up before the log of `ripht serve` started, in the
/// format `args` asks for. Returns what is left for `main` to report.
pub(crate) fn log_failed_start(args: &ServeArgs, problem: Problem) -> Box<dyn Error> {
    let filter = log_filter(args.log_level.as_deref()).unwrap_or_else(|_| EnvFilter::new("info"));
    let Ok(_log) = init_logging(args.log_format, filter) else {
        return Box::new(problem);
    };
    log_failure(Box::new(problem))
}

fn log_failure(error: Box<Problem>) -> Box<dyn Error> {
    // The log level leaves this error out, so `main` prints it.
    if !tracing::enabled!(target: "ripht::server", tracing::Level::ERROR) {
        return error;
    }
    tracing::error!(
        target: "ripht::server",
        event = "server.error",
        error_code = CliProblemCode::ServeFailed.as_str(),
        reason_code = error.code(),
        error = %error.log_message(),
        "ripht serve failed"
    );
    Box::new(ServeErrorRendered)
}

fn run_serve(
    args: ServeArgs,
    config_file: Option<&Path>,
    extensions: &RegisteredExtensions,
    build: Option<&LeasedBuild>,
) -> Result<Option<SignalStop>, Box<Problem>> {
    let started = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            Box::new(Problem::io(
                CliProblemCode::ServeStartFailed,
                "Ripht could not start the web server.",
                &error,
            ))
        })?;
    // Until this listens, a `SIGHUP` ends the start instead of asking for a reload.
    let mut signals = runtime
        .block_on(async { ServerSignals::listen() })
        .map_err(|error| {
            Box::new(Problem::io(
                CliProblemCode::ServeStartFailed,
                "Ripht could not listen for shutdown signals.",
                &error,
            ))
        })?;
    let app = args
        .app
        .canonicalize()
        .map_err(|error| Box::new(application_problem(&args.app, &error)))?;
    let config = resolve_config(&app, config_file, args.config_overrides())
        .map_err(|error| Box::new(settings_problem(error.as_ref())))?;
    for variable in unknown_variables(&config) {
        tracing::warn!(
            target: "ripht::server",
            event = "server.variable_unknown",
            variable = %variable,
            "{}",
            unknown_variable_warning(&variable)
        );
    }
    let mut reload_once_started = false;
    let check = runtime.spawn_blocking({
        let config = config.clone();
        let selected = build.map(|build| (build.store().to_owned(), build.build_id().clone()));
        move || match selected {
            Some((store, id)) => load_build(&store, &id, &config),
            None => load_current_build(
                &served_store_path(&config).map_err(|error| Box::new(home_problem(&error)))?,
                &config,
            ),
        }
    });
    let checked = runtime.block_on(async {
        tokio::select! {
            biased;
            stop = stop_before_ready(&mut signals, &mut reload_once_started) => Err(stop),
            checked = check => Ok(checked.expect("the check of the PHP build does not panic")),
        }
    });
    // The bundle holds the generation's lease, so it must stay in scope until
    // the server has stopped.
    let bundle = match checked {
        Ok(bundle) => bundle?,
        Err(stop) => {
            // Dropping the runtime would wait for the check.
            runtime.shutdown_background();
            return Ok(Some(stopped_start(stop)));
        }
    };
    tracing::info!(
        target: "ripht::server",
        event = "server.build_checked",
        php_version = bundle.metadata().php_version(),
        duration_ms = elapsed_millis(started.elapsed()),
        "checked PHP build {}",
        bundle.metadata().php_version()
    );

    let composer = match runtime.block_on(composer::check(
        &app,
        &bundle,
        args.composer.as_deref(),
        args.dev,
        stop_before_ready(&mut signals, &mut reload_once_started),
    )) {
        Ok(composer) => composer,
        Err(stop) => return Ok(Some(stopped_start(stop))),
    };
    if !composer.is_satisfied() {
        return Err(Box::new(composer_problem(&composer, &app, false)));
    }
    tracing::info!(
        target: "ripht::server",
        event = "server.composer_checked",
        status = composer.summary(),
        duration_ms = elapsed_millis(started.elapsed()),
        "Composer check: {}",
        composer.summary()
    );

    let resolver_config =
        application_resolver_config(config.public_root(), config.front_controller())?;
    let workers = config.workers();
    // The path as given: a reload follows its links again.
    let root = std::path::absolute(&args.app)
        .map_err(|error| Box::new(application_problem(&args.app, &error)))?;
    let mut server = application_server(
        &root,
        &bundle,
        &config,
        resolver_config,
        host_pool_config(workers).map_err(|error| {
            Problem::with_debug(
                CliProblemCode::ServeWorkersInvalid,
                "Ripht could not configure the requested PHP workers.",
                error.as_ref(),
            )
        })?,
        extensions,
    )
    .bind(config.address())
    .drain_workers_on_signal();
    if let Some(entry) = args.child_entry.as_deref() {
        ensure_child_autoload(&app, entry)?;
        server = server.child_entry(entry);
        ensure_child_ini_fits(&server, build, &config, &bundle)?;
    }
    let traced = !config.trace_includes().is_empty() || !config.trace_excludes().is_empty();
    server = server.function_tracing(traced);
    if traced {
        server = server.trace_patterns(TracePatterns::from_lists(
            config.trace_includes().to_vec(),
            config.trace_excludes().to_vec(),
        ));
    }

    runtime.block_on(async move {
        // Marks the start of worker startup: on macOS a worker binary new to the
        // machine is assessed on its first run, so the gap to `server.ready` can
        // reach the worker startup timeout.
        tracing::info!(
            target: "ripht::server",
            event = "server.starting",
            workers = workers.get(),
            duration_ms = elapsed_millis(started.elapsed()),
            "ripht starting {} worker(s)",
            workers.get()
        );
        let (cancel_start, canceled) = tokio::sync::watch::channel(false);
        let startup = server.start_with_cancellation(canceled);
        tokio::pin!(startup);
        let startup_error = |error: ServeError| Box::new(serve_problem(&error, &config, &bundle));
        let mut server = 'startup: {
            let stop = tokio::select! {
                biased;
                stop = stop_before_ready(&mut signals, &mut reload_once_started) => stop,
                result = &mut startup => break 'startup result.map_err(startup_error)?,
            };
            let stop = stopped_start(stop);
            cancel_start.send_replace(true);
            match startup.await {
                Ok(server) => {
                    let request = ShutdownRequest::forced(Some("startup interrupted".to_owned()));
                    server.shutdown(request).await.map_err(startup_error)?;
                }
                Err(error) if error.kind() == ServeErrorKind::WorkerCleanup => {
                    return Err(startup_error(error));
                }
                Err(_) => {}
            }
            return Ok(Some(stop));
        };
        let local_address = server.local_address();
        let control = server.control();
        let (stop_log, log_stopped) = tokio::sync::oneshot::channel();
        let facts = server
            .take_startup_facts()
            .expect("nothing else takes the startup facts");
        let request_log = tokio::spawn(request_log::log_requests(facts, log_stopped));
        tracing::info!(
            target: "ripht::server",
            event = "server.ready",
            address = %local_address,
            workers = workers.get(),
            duration_ms = elapsed_millis(started.elapsed()),
            "ripht listening on {local_address}"
        );
        if reload_once_started {
            roll_workers_in_background(&control);
        }
        let completion = server.wait();
        tokio::pin!(completion);
        let outcome = 'serve: {
            let signal = loop {
                tokio::select! {
                    biased;
                    result = &mut completion => break 'serve result,
                    signal = signals.next() => match signal {
                        ServerSignal::Stop(signal) => break signal,
                        ServerSignal::Reload => roll_workers_in_background(&control),
                    },
                }
            };

            let stop_error = |error: ServeError| {
                Problem::with_debug(
                    CliProblemCode::ServeStopFailed,
                    "Ripht could not stop the web server.",
                    &error,
                )
            };
            control
                .request_shutdown(signal.shutdown_request())
                .await
                .map_err(stop_error)?;

            tokio::select! {
                biased;
                result = &mut completion => break 'serve result,
                () = signals.second_stop(signal) => {}
            }
            let forced = ShutdownRequest::forced(Some("second server signal".to_owned()));
            let snapshot = control.request_shutdown(forced).await.map_err(stop_error)?;
            tracing::info!(
                target: "ripht::server",
                event = "server.forced_shutdown",
                reason = snapshot.reason.as_deref(),
                "ripht forcing shutdown after a second signal"
            );
            completion.await
        };
        let _ = stop_log.send(());
        let _ = request_log.await;
        let outcome = outcome.map_err(|error| Box::new(serve_problem(&error, &config, &bundle)))?;

        let abandoned = outcome.abandoned_request_ids.len();
        if abandoned != 0 {
            let requests = if abandoned == 1 {
                "request"
            } else {
                "requests"
            };
            return Err(Box::new(Problem::reported(
                CliProblemCode::ServeRequestsAbandoned,
                format!("Ripht stopped before {abandoned} queued {requests} could run."),
            )));
        }
        Ok(None)
    })
}

/// Waits for a signal that ends the start. One that asks for a reload sets
/// `reload_once_started`.
async fn stop_before_ready(
    signals: &mut ServerSignals,
    reload_once_started: &mut bool,
) -> StopSignal {
    loop {
        match signals.next().await {
            ServerSignal::Stop(stop) => return stop,
            ServerSignal::Reload => *reload_once_started = true,
        }
    }
}

/// How `ripht` ends after `stop` ended its start.
fn stopped_start(stop: StopSignal) -> SignalStop {
    let signal = match stop {
        #[cfg(unix)]
        StopSignal::Terminate | StopSignal::TerminalClosed => ObservedSignal::Terminate,
        #[cfg(windows)]
        StopSignal::TerminalClosed => ObservedSignal::Interrupt,
        StopSignal::Interrupt => ObservedSignal::Interrupt,
    };

    SignalStop {
        signal,
        deadline: Instant::now() + Duration::from_secs(10),
    }
}

/// Replaces workers one at a time in a background task so a `SIGINT` or
/// `SIGTERM` during a rolling reload still drains cleanly.
fn roll_workers_in_background(control: &HostControl) {
    let control = control.clone();
    tokio::spawn(async move {
        match control.roll_workers(RollRequest::default()).await {
            Ok(outcome) => tracing::info!(
                target: "ripht::server",
                event = "server.workers_rolled",
                replaced = outcome.replaced(),
                duration_ms = u64::try_from(outcome.elapsed().as_millis()).unwrap_or(u64::MAX),
                "ripht replaced {} worker(s)",
                outcome.replaced()
            ),
            Err(error) => tracing::warn!(
                target: "ripht::server",
                event = "server.roll_failed",
                error = %error,
                "ripht could not replace its workers: {error}"
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_logging_is_compact_for_terminals_and_json_for_pipes() {
        assert!(matches!(
            resolve_log_format(LogFormat::Auto, true),
            LogFormat::Compact
        ));
        assert!(matches!(
            resolve_log_format(LogFormat::Auto, false),
            LogFormat::Json
        ));
        assert!(matches!(
            resolve_log_format(LogFormat::Json, true),
            LogFormat::Json
        ));
    }
}
