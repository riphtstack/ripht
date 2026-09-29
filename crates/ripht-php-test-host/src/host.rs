//! The host itself, on the platforms the runtime floor exists on.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ripht::Engine;
use ripht::advanced::app::{ComposerManifestMatch, locate_composer_from, parse_composer};
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::extension::{
    EngineProcess, FingerprintSecret, ForkBoot, RuntimeFloorExtension, SignalEndpoint,
    exit_by_signal,
};
use ripht::command;
use ripht::execution::ExecutionContext;
use ripht::extension::ExtensionSet;
use ripht::process::ObservedSignal;

use crate::echo::EchoEndpoint;

/// The flag that leaves the fingerprint secret uninstalled, so the fingerprint
/// natives refuse `secret_unavailable`.
const NO_FP_SECRET: &str = "--no-fp-secret";

/// The flag that registers the `"signals"` endpoint and observes SIGINT and
/// SIGTERM the way `ripht run` does.
const SIGNALS: &str = "--signals";

/// Enters the engine process before anything else: a process spawned by
/// `ripht_process_run` is this binary, and it boots as a fork child from inside
/// `EngineProcess::enter`. `process` drops before the exit code is returned, so
/// every floor handle is closed and the duplex handlers are joined first. A run
/// ended by an observed signal exits by that signal after the drop.
///
/// `--signals` is read before the engine process is entered, since the endpoint
/// table is fixed there; a fork child is spawned without arguments and never
/// registers the endpoint.
pub(crate) fn main() -> ExitCode {
    let set = ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .extension(EchoEndpoint);
    let set = if std::env::args().skip(2).any(|argument| argument == SIGNALS) {
        set.extension(SignalEndpoint)
    } else {
        set
    };
    let entered = set
        .build()
        .map_err(Box::<dyn Error>::from)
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
        Ok(Ended::Signal(signal)) => {
            drop(process);
            exit_by_signal(signal);
        }
        Err(error) => {
            eprintln!("[test-host] {error}");

            ExitCode::from(1)
        }
    };

    drop(process);

    code
}

/// How a run ended: with the script's exit code, or by an observed signal.
enum Ended {
    Code(ExitCode),
    Signal(ObservedSignal),
}

/// The command line: the script, its environment, and whether to install a secret.
struct Arguments {
    script: PathBuf,
    env: Vec<(String, String)>,
    fingerprint_secret: bool,
    signals: bool,
}

impl Arguments {
    /// Parses `<script> [KEY=VALUE…] [--no-fp-secret] [--signals]`. The flags may
    /// sit anywhere after the script; any other argument without `=` is ignored.
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let script = arguments
            .next()
            .ok_or("usage: test-host <script.php> [KEY=VALUE ...] [--no-fp-secret] [--signals]")?;
        let mut parsed = Self {
            script: PathBuf::from(script),
            env: Vec::new(),
            fingerprint_secret: true,
            signals: false,
        };

        for argument in arguments {
            if argument == NO_FP_SECRET {
                parsed.fingerprint_secret = false;

                continue;
            }

            if argument == SIGNALS {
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
    let signals = if arguments.signals {
        Some(process.observe_signals()?)
    } else {
        None
    };

    let mut context = ExecutionContext::script(arguments.script);
    for (key, value) in &arguments.env {
        context = context.env(key, value);
    }

    let result = Engine::execute(context);

    // Once a signal arrived, the exit is the signal's, whatever PHP returned.
    if let Some(signal) = signals.and_then(|watch| watch.settle()) {
        return Ok(Ended::Signal(signal));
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
