//! Runs `composer check-platform-reqs --lock --format=json` against the
//! selected PHP build.
//!
//! Used by `ripht serve`, `ripht doctor`, and `ripht ext check` to verify that
//! the chosen PHP version and extensions satisfy an application's
//! `composer.lock` before serving traffic. Runs Composer in its own process
//! group with bounded stdout/stderr capture and a 60-second timeout, preferring
//! `--composer`, then a local `composer.phar`, then the Composer in Ripht. The
//! selected build's PHP runs both PHARs. Ctrl-C reaches only `ripht`, which
//! ends the whole group. What Composer leaves running in its group ends with it.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use command_group::{AsyncCommandGroup, AsyncGroupChild};
use ripht::PhpBuild;
use ripht::advanced::execution::php_path;
#[cfg(unix)]
use ripht::advanced::execution::signal_action;
#[cfg(unix)]
use ripht::advanced::extension::exit_by_signal;
use ripht::advanced::serve::{ServerSignal, ServerSignals, StopSignal};
#[cfg(unix)]
use ripht::process::ObservedSignal;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

#[cfg(feature = "composer")]
pub(crate) mod bundled;

const COMPOSER_TIMEOUT: Duration = Duration::from_secs(60);
const COMPOSER_STDOUT_LIMIT: usize = 64 * 1024;
const COMPOSER_STDERR_LIMIT: usize = 16 * 1024;
/// How long output may still come once Composer and its group have ended. Only a
/// program that left the group and holds the output uses it up.
const LAST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);
/// Keeps the console's Ctrl-C from a process and what it starts.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ComposerStatus {
    Passed,
    Failed,
    NotApplicable,
    Error,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ComposerLockStatus {
    Used,
    Missing,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(
    dead_code,
    reason = "the `composer` feature decides between NotFound and Unavailable"
)]
pub(crate) enum ComposerFailureCode {
    LockMissing,
    NotFound,
    Unavailable,
    PathInvalid,
    SpawnFailed,
    ExitNonzero,
    Timeout,
    InvalidJson,
}

impl ComposerFailureCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::LockMissing => "composer_lock_missing",
            Self::NotFound => "composer_not_found",
            Self::Unavailable => "composer_unavailable",
            Self::PathInvalid => "composer_path_invalid",
            Self::SpawnFailed => "composer_spawn_failed",
            Self::ExitNonzero => "composer_exit_nonzero",
            Self::Timeout => "composer_timeout",
            Self::InvalidJson => "composer_invalid_json",
        }
    }

    const fn status(self) -> ComposerStatus {
        match self {
            Self::LockMissing | Self::ExitNonzero => ComposerStatus::Failed,
            Self::NotFound
            | Self::Unavailable
            | Self::PathInvalid
            | Self::SpawnFailed
            | Self::Timeout
            | Self::InvalidJson => ComposerStatus::Error,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ComposerReport {
    pub(crate) status: ComposerStatus,
    pub(crate) lock: ComposerLockStatus,
    pub(crate) dev: bool,
    pub(crate) details: Option<Value>,
    pub(crate) error: Option<String>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    #[serde(skip)]
    pub(crate) failure_code: Option<ComposerFailureCode>,
}

impl ComposerReport {
    fn new(dev: bool, status: ComposerStatus, lock: ComposerLockStatus) -> Self {
        Self {
            status,
            lock,
            dev,
            details: None,
            error: None,
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
            failure_code: None,
        }
    }

    fn passed(dev: bool) -> Self {
        Self::new(dev, ComposerStatus::Passed, ComposerLockStatus::Used)
    }

    fn did_not_run(dev: bool, error: &std::io::Error) -> Self {
        Self::passed(dev).failed(
            ComposerFailureCode::SpawnFailed,
            format!("Composer did not run: {error}"),
        )
    }

    fn failed(self, code: ComposerFailureCode, error: impl Into<String>) -> Self {
        Self {
            status: code.status(),
            error: Some(error.into()),
            timed_out: code == ComposerFailureCode::Timeout,
            failure_code: Some(code),
            ..self
        }
    }

    pub(crate) fn is_satisfied(&self) -> bool {
        matches!(
            self.status,
            ComposerStatus::Passed | ComposerStatus::NotApplicable
        )
    }

    /// What the packages need and this PHP build does not have.
    pub(crate) fn unmet_requirements(&self) -> Vec<String> {
        let entries = self.details.as_ref().and_then(Value::as_array);
        entries
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let name = entry["name"].as_str()?;
                let needed = &entry["failed_requirement"];
                let package = match needed["source"].as_str() {
                    None | Some("__root__") => "the application",
                    Some(package) => package,
                };
                match entry["status"].as_str()? {
                    "missing" => Some(format!("{package} needs {name}, which is missing")),
                    "failed" => Some(format!(
                        "{package} needs {name} {}, and this build has {}",
                        needed["constraint"].as_str()?,
                        entry["version"].as_str()?
                    )),
                    _ => None,
                }
            })
            .collect()
    }

    pub(crate) fn summary(&self) -> &'static str {
        match self.status {
            ComposerStatus::Passed => "passed",
            ComposerStatus::Failed => "failed",
            ComposerStatus::NotApplicable => "not applicable",
            ComposerStatus::Error => "error",
        }
    }
}

struct ComposerInvocation {
    program: ComposerProgram,
    args: Vec<String>,
}

enum ComposerProgram {
    BuildPhp,
    Executable(PathBuf),
}

/// Why Composer has no result.
#[derive(Debug)]
enum Unfinished {
    Failed(std::io::Error),
    Stopped(StopSignal),
}

impl From<std::io::Error> for Unfinished {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error)
    }
}

#[derive(Default)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

/// [`check`] for a command without a runtime. From here on a signal ends the command,
/// and Composer first while it runs.
pub(crate) fn check_blocking(
    app: &Path,
    bundle: &PhpBuild,
    composer_bin: Option<&Path>,
    dev: bool,
) -> ComposerReport {
    let listening = check_runtime().and_then(|runtime| {
        let signals = runtime.block_on(async { EndSignals::listen() })?;
        Ok((runtime, signals))
    });
    let (runtime, mut signals) = match listening {
        Ok(listening) => listening,
        Err(error) => return ComposerReport::did_not_run(dev, &error),
    };
    let checked = runtime.block_on(check(app, bundle, composer_bin, dev, signals.next()));
    let report = match checked {
        Ok(report) => report,
        Err(stop) => end_by(stop),
    };

    // The installed handlers stay, so a signal no longer ends the process by itself.
    std::thread::spawn(move || end_by(runtime.block_on(signals.next())));

    report
}

/// The signals that end a command which cannot reload.
struct EndSignals {
    signals: ServerSignals,
    /// The signals that were ignored at the start, as `nohup` leaves `SIGHUP`.
    ignored: Vec<ServerSignal>,
}

impl EndSignals {
    fn listen() -> std::io::Result<Self> {
        // Asked first: the listener takes the place of an ignored signal.
        #[cfg(unix)]
        let ignored = ignored_signals()?;
        #[cfg(windows)]
        let ignored = Vec::new();

        Ok(Self {
            signals: ServerSignals::listen()?,
            ignored,
        })
    }

    async fn next(&mut self) -> StopSignal {
        loop {
            match self.signals.next().await {
                signal if self.ignored.contains(&signal) => {}
                ServerSignal::Stop(stop) => return stop,
                ServerSignal::Reload => return StopSignal::TerminalClosed,
            }
        }
    }
}

#[cfg(unix)]
fn ignored_signals() -> std::io::Result<Vec<ServerSignal>> {
    let mut ignored = Vec::new();

    for (number, signal) in [
        (libc::SIGINT, ServerSignal::Stop(StopSignal::Interrupt)),
        (libc::SIGTERM, ServerSignal::Stop(StopSignal::Terminate)),
        (libc::SIGHUP, ServerSignal::Reload),
    ] {
        if signal_action(number)?.sa_sigaction == libc::SIG_IGN {
            ignored.push(signal);
        }
    }

    Ok(ignored)
}

#[cfg(unix)]
fn end_by(stop: StopSignal) -> ! {
    match stop {
        StopSignal::Interrupt => exit_by_signal(ObservedSignal::Interrupt),
        StopSignal::Terminate => exit_by_signal(ObservedSignal::Terminate),
        // The status a shell reports for a program SIGHUP ended.
        StopSignal::TerminalClosed => std::process::exit(129),
    }
}

/// Exits with the status Windows gives a program that Ctrl-C ended.
#[cfg(windows)]
fn end_by(_: StopSignal) -> ! {
    std::process::exit(windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT)
}

fn check_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// Checks the application's requirements. When `stopped` comes first, ends Composer and
/// returns the signal.
pub(crate) async fn check(
    app: &Path,
    bundle: &PhpBuild,
    composer_bin: Option<&Path>,
    dev: bool,
    stopped: impl Future<Output = StopSignal>,
) -> Result<ComposerReport, StopSignal> {
    let app = &*php_path(app);
    let composer_json = app.join("composer.json");
    if !composer_json.is_file() {
        return Ok(ComposerReport::new(
            dev,
            ComposerStatus::NotApplicable,
            ComposerLockStatus::NotApplicable,
        ));
    }

    let lock = app.join("composer.lock");
    if !lock.is_file() {
        return Ok(
            ComposerReport::new(dev, ComposerStatus::Failed, ComposerLockStatus::Missing).failed(
                ComposerFailureCode::LockMissing,
                "composer.lock is required when composer.json exists",
            ),
        );
    }

    let mut invocation = match resolve_composer(app, bundle, composer_bin) {
        Ok(invocation) => invocation,
        Err((code, error)) => return Ok(ComposerReport::passed(dev).failed(code, error)),
    };
    if cfg!(windows) {
        // `cmd.exe` runs `composer.bat` in the Windows directory when the app is on a share.
        invocation
            .args
            .push(format!("--working-dir={}", app.display()));
    }
    invocation.args.extend(
        [
            "check-platform-reqs",
            "--no-plugins",
            "--no-scripts",
            "--lock",
            "--format=json",
        ]
        .map(str::to_owned),
    );
    if !dev {
        invocation.args.push("--no-dev".to_string());
    }

    match run_composer(invocation, bundle, app, dev, stopped).await {
        Ok(report) => Ok(report),
        Err(Unfinished::Failed(error)) => Ok(ComposerReport::did_not_run(dev, &error)),
        Err(Unfinished::Stopped(stop)) => Err(stop),
    }
}

async fn run_composer(
    invocation: ComposerInvocation,
    bundle: &PhpBuild,
    app: &Path,
    dev: bool,
    stopped: impl Future<Output = StopSignal>,
) -> Result<ComposerReport, Unfinished> {
    let command = match invocation.program {
        ComposerProgram::BuildPhp => bundle.php_command().map_err(std::io::Error::other)?,
        ComposerProgram::Executable(program) => Command::new(program),
    };

    run_composer_with_timeout(
        command,
        invocation.args,
        app,
        dev,
        COMPOSER_TIMEOUT,
        stopped,
    )
    .await
}

async fn run_composer_with_timeout(
    mut command: Command,
    args: Vec<String>,
    app: &Path,
    dev: bool,
    timeout: Duration,
    stopped: impl Future<Output = StopSignal>,
) -> Result<ComposerReport, Unfinished> {
    // Composer refuses to start without a home. An empty one holds no plugins or settings.
    let home = tempfile::tempdir()?;
    command
        .args(args)
        .current_dir(app)
        .env("COMPOSER_HOME", home.path())
        // Unset, Composer runs git, hg, fossil and svn to guess a version this check never reads.
        .env("COMPOSER_ROOT_VERSION", "1.0.0")
        // Unset, Composer runs `sudo -K`, which ends the user's cached `sudo` login.
        .env("COMPOSER_ALLOW_SUPERUSER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Unset, Windows looks in the app first for the programs that Composer runs: `cmd`, `stty`
    // and `mode`.
    #[cfg(windows)]
    command.env("NoDefaultCurrentDirectoryInExePath", "1");

    let mut group = command.group();
    // A killed `ripht` ends Composer too.
    #[cfg(windows)]
    group
        .kill_on_drop(true)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    let mut child = group.spawn()?;
    let mut stdout = CapturedOutput::default();
    let mut stderr = CapturedOutput::default();

    let status = tokio::select! {
        biased;
        stop = stopped => {
            let _ = child.kill().await;
            return Err(Unfinished::Stopped(stop));
        }
        finished = finish(&mut child, &mut stdout, &mut stderr) => match finished {
            Ok(()) => Some(child.inner().wait().await?),
            Err(error) => {
                let _ = child.kill().await;
                return Err(error.into());
            }
        },
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            None
        }
    };
    let report = ComposerReport {
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
        ..ComposerReport::passed(dev)
    };
    let Some(status) = status else {
        return Ok(report.failed(
            ComposerFailureCode::Timeout,
            format!("Composer timed out after {} seconds", timeout.as_secs()),
        ));
    };

    let report = ComposerReport {
        details: serde_json::from_slice(&stdout.bytes).ok(),
        exit_code: status.code(),
        ..report
    };
    if !status.success() {
        // The report on stdout is in `details`. Any other text there says why Composer ended.
        let written = if stderr.bytes.is_empty() && report.details.is_none() {
            &stdout.bytes
        } else {
            &stderr.bytes
        };
        let written = String::from_utf8_lossy(written);
        return Ok(report.failed(
            ComposerFailureCode::ExitNonzero,
            if written.is_empty() {
                format!("Composer exited with {status}")
            } else {
                written.into_owned()
            },
        ));
    }
    if report.details.is_none() {
        return Ok(report.failed(
            ComposerFailureCode::InvalidJson,
            "Composer returned invalid JSON for --format=json",
        ));
    }

    Ok(report)
}

/// Reads what Composer writes until it has ended, then ends what it left running in its
/// group. On macOS and Linux Composer stays unreaped, so that its group's id cannot name
/// another group.
async fn finish(
    composer: &mut AsyncGroupChild,
    stdout: &mut CapturedOutput,
    stderr: &mut CapturedOutput,
) -> std::io::Result<()> {
    let child = composer.inner();
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(std::io::Error::other("Composer's output was not piped"));
    };
    let output = async {
        tokio::try_join!(
            capture_bounded(stdout_pipe, COMPOSER_STDOUT_LIMIT, stdout),
            capture_bounded(stderr_pipe, COMPOSER_STDERR_LIMIT, stderr),
        )
    };
    tokio::pin!(output);

    let output_ended = tokio::select! {
        read = &mut output => {
            read?;
            true
        }
        exited = wait_for_exit(composer) => {
            exited?;
            false
        }
    };
    if output_ended {
        wait_for_exit(composer).await?;
    }
    let _ = composer.start_kill();

    if !output_ended && let Ok(read) = tokio::time::timeout(LAST_OUTPUT_TIMEOUT, output).await {
        read?;
    }

    Ok(())
}

/// Waits until Composer itself has ended, without reaping it.
#[cfg(unix)]
async fn wait_for_exit(composer: &mut AsyncGroupChild) -> std::io::Result<()> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    use tokio::signal::unix::{SignalKind, signal};

    let mut child_ended = signal(SignalKind::child())?;
    let pid = composer
        .id()
        .and_then(|id| Pid::from_raw(id.cast_signed()))
        .expect("Composer has not been reaped");
    let unreaped = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;

    // macOS also reports a child that is only stopped.
    while waitid(WaitId::Pid(pid), unreaped)?.is_none_or(|status| status.stopped()) {
        child_ended.recv().await;
    }

    Ok(())
}

/// Waits until Composer itself has ended.
#[cfg(windows)]
async fn wait_for_exit(composer: &mut AsyncGroupChild) -> std::io::Result<()> {
    composer.inner().wait().await.map(drop)
}

async fn capture_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    captured: &mut CapturedOutput,
) -> std::io::Result<()> {
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let keep = read.min(limit - captured.bytes.len());
        captured.bytes.extend_from_slice(&buffer[..keep]);
        captured.truncated |= keep < read;
    }
}

fn resolve_composer(
    app: &Path,
    bundle: &PhpBuild,
    explicit: Option<&Path>,
) -> Result<ComposerInvocation, (ComposerFailureCode, String)> {
    if let Some(path) = explicit {
        return invocation_for_path(path, bundle);
    }

    let local = app.join("composer.phar");
    if local.is_file() {
        return Ok(ComposerInvocation {
            program: ComposerProgram::BuildPhp,
            args: vec![local.to_string_lossy().into_owned()],
        });
    }

    #[cfg(feature = "composer")]
    return match bundled::phar() {
        Ok(phar) => Ok(ComposerInvocation {
            program: ComposerProgram::BuildPhp,
            args: vec![phar.to_string_lossy().into_owned()],
        }),
        Err(error) => Err((ComposerFailureCode::Unavailable, error)),
    };
    #[cfg(not(feature = "composer"))]
    Err((
        ComposerFailureCode::NotFound,
        "This Ripht has no bundled Composer. Pass --composer PATH.".to_owned(),
    ))
}

fn invocation_for_path(
    path: &Path,
    bundle: &PhpBuild,
) -> Result<ComposerInvocation, (ComposerFailureCode, String)> {
    let invalid = |reason: String| {
        (
            ComposerFailureCode::PathInvalid,
            format!("'{}' {reason}", path.display()),
        )
    };
    if !path.is_file() {
        return Err(invalid("is not a file".to_owned()));
    }
    let path =
        dunce::canonicalize(path).map_err(|error| invalid(format!("did not open: {error}")))?;
    // The check compares the app with the PHP running Composer.
    let selected_php_runs_it = is_php_script(&path) && has_phar(bundle);
    if is_executable_program(&path) && !selected_php_runs_it {
        Ok(ComposerInvocation {
            program: ComposerProgram::Executable(path),
            args: Vec::new(),
        })
    } else {
        Ok(ComposerInvocation {
            program: ComposerProgram::BuildPhp,
            args: vec![php_path(&path).to_string_lossy().into_owned()],
        })
    }
}

fn is_executable_program(path: &Path) -> bool {
    crate::locations::is_executable(path)
        && (cfg!(unix)
            || path.extension().is_some_and(|extension| {
                ["exe", "bat", "cmd"]
                    .iter()
                    .any(|program| extension.eq_ignore_ascii_case(program))
            }))
}

/// Whether the file's first line names a `php` to run it.
fn is_php_script(path: &Path) -> bool {
    let mut line = Vec::new();
    let read = File::open(path)
        .and_then(|file| BufReader::new(file.take(256)).read_until(b'\n', &mut line));

    read.is_ok()
        && line.strip_prefix(b"#!").is_some_and(|interpreter| {
            String::from_utf8_lossy(interpreter)
                .split_whitespace()
                .filter_map(|word| word.rsplit('/').next())
                .any(|program| program.starts_with("php"))
        })
}

fn has_phar(bundle: &PhpBuild) -> bool {
    bundle
        .metadata()
        .extensions()
        .iter()
        .any(|extension| extension.name().as_str() == "phar")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run_script(script: &str, timeout: Duration) -> ComposerReport {
        let app = tempfile::tempdir().unwrap();
        let args = vec!["-c".to_string(), script.to_string()];

        check_runtime()
            .unwrap()
            .block_on(run_composer_with_timeout(
                Command::new("sh"),
                args,
                app.path(),
                false,
                timeout,
                std::future::pending(),
            ))
            .unwrap()
    }

    #[test]
    fn timed_out_composer_reports_the_typed_timeout_code() {
        let report = run_script("sleep 60", Duration::from_millis(20));

        assert_eq!(report.failure_code, Some(ComposerFailureCode::Timeout));
        assert!(report.timed_out);
    }

    /// Composer writes this one to stdout: a PHP without `phar` cannot run its PHAR.
    #[test]
    fn a_failure_that_composer_writes_to_stdout_is_reported() {
        let report = run_script("echo 'phar is missing'; exit 1", COMPOSER_TIMEOUT);

        assert_eq!(report.failure_code, Some(ComposerFailureCode::ExitNonzero));
        assert_eq!(report.error.as_deref(), Some("phar is missing\n"));
    }

    #[test]
    fn a_stopped_composer_finishes_once_it_continues() {
        let report = run_script(
            "(while sleep 0.2; do kill -CONT $$; done) & kill -STOP $$; echo '{}'",
            COMPOSER_TIMEOUT,
        );

        assert_eq!(report.error, None);
        assert_eq!(report.details, Some(serde_json::json!({})));
    }

    #[test]
    fn a_failed_check_has_a_code_that_scripts_can_match() {
        use ComposerFailureCode as Code;

        for (failure, code) in [
            (Code::LockMissing, "composer_lock_missing"),
            (Code::NotFound, "composer_not_found"),
            (Code::Unavailable, "composer_unavailable"),
            (Code::PathInvalid, "composer_path_invalid"),
            (Code::SpawnFailed, "composer_spawn_failed"),
            (Code::ExitNonzero, "composer_exit_nonzero"),
            (Code::Timeout, "composer_timeout"),
            (Code::InvalidJson, "composer_invalid_json"),
        ] {
            assert_eq!(failure.as_str(), code);
        }
    }

    #[test]
    fn composer_is_told_a_root_version() {
        let report = run_script(r#"echo "\"$COMPOSER_ROOT_VERSION\"""#, COMPOSER_TIMEOUT);

        assert_eq!(report.details, Some(Value::from("1.0.0")));
    }
}
