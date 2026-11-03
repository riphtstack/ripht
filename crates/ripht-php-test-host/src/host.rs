//! The host itself, on the platforms the runtime floor exists on.
//!
//! The `"signals"` endpoint and signal observation are Unix only. On Windows a
//! run is the floor, `echo`, the offload jobs, and the fork boot, and the signal
//! flags refuse.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use crate::delayed_signals::DelayedSignalEndpoint;
use crate::echo::EchoEndpoint;
use crate::offload::OffloadJobs;
use ripht::Engine;
use ripht::advanced::app::{ComposerManifestMatch, locate_composer_from, parse_composer};
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::extension::{
    EngineProcess, FingerprintSecret, ForkBoot, RuntimeFloorExtension,
};
#[cfg(unix)]
use ripht::advanced::extension::{
    SignalEndpoint, SignalShutdown, SignalShutdownWatch, SignalStop, SignalWatch, exit_by_signal,
};
use ripht::command;
use ripht::execution::ExecutionContext;
use ripht::extension::ExtensionSet;

/// The flag that leaves the fingerprint secret uninstalled, so the fingerprint
/// natives refuse `secret_unavailable`.
const NO_FP_SECRET: &str = "--no-fp-secret";

/// The flag that registers the `"signals"` endpoint and observes SIGINT and
/// SIGTERM the way `ripht run` does.
const SIGNALS: &str = "--signals";

/// The flag, `--signals-subscribe-delay=<ms>`, that implies `--signals` and
/// registers a `"signals"` endpoint whose every subscription sleeps `<ms>`
/// milliseconds before the floor's handler registers it.
const SIGNALS_SUBSCRIBE_DELAY: &str = "--signals-subscribe-delay=";

/// The flag, `--signals-stop-bound=<ms>`, that implies `--signals` and observes
/// them with a stop bound of `<ms>` milliseconds instead of the default.
const SIGNALS_STOP_BOUND: &str = "--signals-stop-bound=";

/// The flag, `--signals-cleanup-bound=<ms>`, that gives a host a separate
/// cleanup budget after its signal-triggered run ends.
const SIGNALS_CLEANUP_BOUND: &str = "--signals-cleanup-bound=";

/// The refusal of every signal flag on Windows.
#[cfg(windows)]
const NO_SIGNALS: &str = "--signals, --signals-subscribe-delay, --signals-stop-bound and \
                          --signals-cleanup-bound need SIGINT and SIGTERM, which windows does \
                          not deliver";

const USAGE: &str = "usage: test-host <script.php> [KEY=VALUE ...] [--no-fp-secret] [--signals] [--signals-subscribe-delay=<ms>] [--signals-stop-bound=<ms>] [--signals-cleanup-bound=<ms>]";

/// Enters the engine process before anything else: a process spawned by
/// `ripht_process_run` is this binary, and it boots as a fork child from inside
/// `EngineProcess::enter`. `process` drops before the exit code is returned, so
/// every floor handle is closed and the duplex handlers are joined first. A run
/// ended by an observed signal exits by that signal after the drop.
///
/// `--signals` and `--signals-subscribe-delay` are read before the engine process
/// is entered, since the endpoint table is fixed there; a fork child is spawned
/// without arguments and never registers the endpoint.
pub(crate) fn main() -> ExitCode {
    let entered = extensions()
        .and_then(|set| set.build().map_err(Box::from))
        .and_then(|registered| EngineProcess::enter(registered).map_err(Box::from));

    let process = match entered {
        Ok(process) => process,
        Err(error) => {
            eprintln!("[test-host] {error}");

            return ExitCode::from(1);
        }
    };

    let code = match run(&process) {
        Ok(Ended::Code(code)) => code,
        #[cfg(unix)]
        Ok(Ended::Signal(stop)) => {
            process.shutdown_by(stop.deadline);
            exit_by_signal(stop.signal);
        }
        #[cfg(unix)]
        Ok(Ended::Shutdown(stop)) => {
            process.shutdown_by(stop.cleanup_deadline);
            exit_by_signal(stop.signal);
        }
        Err(error) => {
            eprintln!("[test-host] {error}");

            ExitCode::from(1)
        }
    };

    drop(process);

    code
}

/// The floor, `echo`, the test offload jobs, and the `"signals"` endpoint the
/// flags after the script ask for: the delayed one when a subscribe delay is
/// given, else the floor's own with `--signals`.
#[cfg(unix)]
fn extensions() -> Result<ExtensionSet, Box<dyn Error>> {
    let mut signals = false;
    let mut delay = None;

    for argument in std::env::args().skip(2) {
        if argument == SIGNALS
            || argument.starts_with(SIGNALS_STOP_BOUND)
            || argument.starts_with(SIGNALS_CLEANUP_BOUND)
        {
            signals = true;
        } else if let Some(parsed) = subscribe_delay(&argument) {
            delay = Some(parsed?);
        }
    }

    let set = ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .extension(EchoEndpoint)
        .extension(OffloadJobs);

    Ok(match delay {
        Some(delay) => set.extension(DelayedSignalEndpoint::new(delay)),
        None if signals => set.extension(SignalEndpoint),
        None => set,
    })
}

/// The floor, `echo`, and the test offload jobs. Windows registers no
/// `"signals"` endpoint; [`run`] refuses the signal flags.
#[cfg(windows)]
fn extensions() -> Result<ExtensionSet, Box<dyn Error>> {
    Ok(ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .extension(EchoEndpoint)
        .extension(OffloadJobs))
}

/// The delay a `--signals-subscribe-delay=<ms>` argument names, or `None` for any
/// other argument.
#[cfg(unix)]
fn subscribe_delay(argument: &str) -> Option<Result<Duration, Box<dyn Error>>> {
    let millis = argument.strip_prefix(SIGNALS_SUBSCRIBE_DELAY)?;

    Some(milliseconds(SIGNALS_SUBSCRIBE_DELAY, millis))
}

/// The stop bound a `--signals-stop-bound=<ms>` argument names, or `None` for any
/// other argument. Zero parses; the engine process refuses it.
#[cfg(unix)]
fn stop_bound(argument: &str) -> Option<Result<Duration, Box<dyn Error>>> {
    let millis = argument.strip_prefix(SIGNALS_STOP_BOUND)?;

    Some(milliseconds(SIGNALS_STOP_BOUND, millis))
}

/// The cleanup bound a `--signals-cleanup-bound=<ms>` argument names, or `None`
/// for any other argument. Zero parses; the engine process refuses it.
#[cfg(unix)]
fn cleanup_bound(argument: &str) -> Option<Result<Duration, Box<dyn Error>>> {
    let millis = argument.strip_prefix(SIGNALS_CLEANUP_BOUND)?;

    Some(milliseconds(SIGNALS_CLEANUP_BOUND, millis))
}

#[cfg(unix)]
fn milliseconds(flag: &str, millis: &str) -> Result<Duration, Box<dyn Error>> {
    millis
        .parse()
        .map(Duration::from_millis)
        .map_err(|error| format!("{flag}{millis}: {error}").into())
}

/// How a run ended: with the script's exit code, or by an observed signal.
enum Ended {
    Code(ExitCode),
    #[cfg(unix)]
    Signal(SignalStop),
    #[cfg(unix)]
    Shutdown(SignalShutdown),
}

#[cfg(unix)]
enum SignalObservation {
    Stop(SignalWatch),
    Shutdown(SignalShutdownWatch),
}

/// The command line: the script, its environment, and whether to install a secret.
struct Arguments {
    script: PathBuf,
    env: Vec<(String, String)>,
    fingerprint_secret: bool,
    signals: bool,
    #[cfg(unix)]
    stop_bound: Option<Duration>,
    #[cfg(unix)]
    cleanup_bound: Option<Duration>,
}

impl Arguments {
    /// Parses `<script> [KEY=VALUE…] [--no-fp-secret] [--signals]
    /// [--signals-subscribe-delay=<ms>] [--signals-stop-bound=<ms>]
    /// [--signals-cleanup-bound=<ms>]`. The flags may sit anywhere after the
    /// script; any other argument without `=` is ignored. The subscribe delay
    /// and either bound imply `--signals`; the delay is applied by [`extensions`].
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let script = arguments.next().ok_or(USAGE)?;
        let mut parsed = Self {
            script: PathBuf::from(script),
            env: Vec::new(),
            fingerprint_secret: true,
            signals: false,
            #[cfg(unix)]
            stop_bound: None,
            #[cfg(unix)]
            cleanup_bound: None,
        };

        for argument in arguments {
            if argument == NO_FP_SECRET {
                parsed.fingerprint_secret = false;

                continue;
            }

            #[cfg(unix)]
            if let Some(bound) = stop_bound(&argument) {
                parsed.signals = true;
                parsed.stop_bound = Some(bound?);

                continue;
            }

            #[cfg(unix)]
            if let Some(bound) = cleanup_bound(&argument) {
                parsed.signals = true;
                parsed.cleanup_bound = Some(bound?);

                continue;
            }

            if argument == SIGNALS
                || argument.starts_with(SIGNALS_SUBSCRIBE_DELAY)
                || argument.starts_with(SIGNALS_STOP_BOUND)
                || argument.starts_with(SIGNALS_CLEANUP_BOUND)
            {
                parsed.signals = true;

                continue;
            }

            if let Some((key, value)) = argument.split_once('=') {
                parsed.env.push((key.to_string(), value.to_string()));
            }
        }

        Ok(parsed)
    }
}

fn run(process: &EngineProcess) -> Result<Ended, Box<dyn Error>> {
    let arguments = Arguments::parse(std::env::args().skip(1))?;

    #[cfg(windows)]
    if arguments.signals {
        return Err(NO_SIGNALS.into());
    }

    if let Some(boot) = script_fork_boot(&std::path::absolute(&arguments.script)?) {
        process.fork_boot(boot)?;
    }

    if arguments.fingerprint_secret {
        process.fingerprint_secret(FingerprintSecret::ephemeral()?)?;
    }

    // `max_execution_time=0` is set explicitly: `ripht_reactor_wait` and
    // `ripht_fd_poll` may block without bound, and the floor clamps a wait to the
    // remaining execution budget.
    process.start(
        SapiConfig::new()
            .sapi_name("cli")
            .ini_entry("max_execution_time", "0"),
    )?;
    #[cfg(unix)]
    let signals = match (
        arguments.signals,
        arguments.stop_bound,
        arguments.cleanup_bound,
    ) {
        (true, stop, Some(cleanup)) => Some(SignalObservation::Shutdown(
            process.observe_signals_with_cleanup(
                stop.unwrap_or(EngineProcess::DEFAULT_STOP_BOUND),
                cleanup,
            )?,
        )),
        (true, Some(bound), None) => Some(SignalObservation::Stop(
            process.observe_signals_within(bound)?,
        )),
        (true, None, None) => Some(SignalObservation::Stop(process.observe_signals()?)),
        (false, _, _) => None,
    };

    let mut context = ExecutionContext::script(arguments.script);
    for (key, value) in &arguments.env {
        context = context.env(key, value);
    }

    #[cfg(unix)]
    let _capabilities = process.capability_scope()?;
    let result = Engine::execute(context);

    // Once a signal arrived, the exit is the signal's, whatever PHP returned.
    #[cfg(unix)]
    if let Some(signals) = signals {
        match signals {
            SignalObservation::Stop(watch) => {
                if let Some(signal) = watch.settle() {
                    return Ok(Ended::Signal(signal));
                }
            }
            SignalObservation::Shutdown(watch) => {
                if let Some(signal) = watch.settle() {
                    return Ok(Ended::Shutdown(signal));
                }
            }
        }
    }

    let result = result?;

    let mut stdout = io::stdout().lock();
    stdout.write_all(result.body_string().as_bytes())?;
    stdout.flush()?;

    if result.has_errors() {
        eprintln!("[test-host] php reported errors");
    }

    Ok(Ended::Code(ExitCode::from(command::exit_code(&result))))
}

/// The fork boot for a script: the autoload file of the Composer project that
/// holds it, found from the script's directory upward. A script outside any
/// Composer project has none, and so does one whose manifest cannot be read or
/// parsed, or whose autoload file does not exist because Composer never installed:
/// the fork boot only matters to a script that forks, so none of these may stop a
/// script that never does. Without a boot, `ripht_process_run` refuses
/// `fork_boot_unavailable`.
///
/// A copy of `ripht run`'s resolution (`crates/ripht-cli/src/run.rs`).
fn script_fork_boot(script: &Path) -> Option<ForkBoot> {
    let directory = script.parent()?;
    let location = locate_composer_from(directory, ComposerManifestMatch::File).ok()??;
    let project = parse_composer(&location).ok()?;
    let autoload = project.vendor_directory().join("autoload.php");

    autoload.is_file().then(|| ForkBoot::autoload(autoload))
}
