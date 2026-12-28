//! Runs `composer check-platform-reqs --lock --format=json` against the
//! selected PHP build.
//!
//! Used by `ripht serve`, `ripht doctor`, and `ripht ext check` to verify that
//! the chosen PHP version and extensions satisfy an application's
//! `composer.lock` before serving traffic. Runs Composer in its own process
//! group with bounded stdout/stderr capture and a 60-second timeout, preferring
//! `--composer`, then a local `composer.phar` (executed with the selected
//! build's PHP), then `composer` on `PATH`.

use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use command_group::AsyncCommandGroup;
use ripht::PhpBuild;
use ripht::advanced::execution::php_path;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const COMPOSER_TIMEOUT: Duration = Duration::from_secs(60);
const COMPOSER_STDOUT_LIMIT: usize = 64 * 1024;
const COMPOSER_STDERR_LIMIT: usize = 16 * 1024;
/// Composer's file names on `PATH`. On Windows the PHAR comes first because
/// Ripht's PHP runs it, while `composer.bat` runs the `php` on `PATH`.
const COMPOSER_NAMES: &[&str] = if cfg!(windows) {
    &[
        "composer.phar",
        "composer.exe",
        "composer.bat",
        "composer.cmd",
    ]
} else {
    &["composer"]
};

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
pub(crate) enum ComposerFailureCode {
    LockMissing,
    NotFound,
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
            Self::PathInvalid => "composer_path_invalid",
            Self::SpawnFailed => "composer_spawn_failed",
            Self::ExitNonzero => "composer_exit_nonzero",
            Self::Timeout => "composer_timeout",
            Self::InvalidJson => "composer_invalid_json",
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
    pub(crate) fn not_applicable(dev: bool) -> Self {
        Self {
            status: ComposerStatus::NotApplicable,
            lock: ComposerLockStatus::NotApplicable,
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

    pub(crate) fn missing_lock(dev: bool) -> Self {
        Self {
            status: ComposerStatus::Failed,
            lock: ComposerLockStatus::Missing,
            dev,
            details: None,
            error: Some("composer.lock is required when composer.json exists".to_string()),
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
            failure_code: Some(ComposerFailureCode::LockMissing),
        }
    }

    pub(crate) fn error(dev: bool, failure_code: ComposerFailureCode, message: String) -> Self {
        Self {
            status: ComposerStatus::Error,
            lock: ComposerLockStatus::Used,
            dev,
            details: None,
            error: Some(message),
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
            failure_code: Some(failure_code),
        }
    }

    pub(crate) fn timed_out(
        dev: bool,
        timeout: Duration,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        Self {
            status: ComposerStatus::Error,
            lock: ComposerLockStatus::Used,
            dev,
            details: None,
            error: Some(format!(
                "Composer timed out after {} seconds",
                timeout.as_secs()
            )),
            exit_code: None,
            timed_out: true,
            stdout_truncated,
            stderr_truncated,
            failure_code: Some(ComposerFailureCode::Timeout),
        }
    }

    pub(crate) fn failed(
        dev: bool,
        details: Option<Value>,
        error: String,
        exit_code: Option<i32>,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        Self {
            status: ComposerStatus::Failed,
            lock: ComposerLockStatus::Used,
            dev,
            details,
            error: Some(error),
            exit_code,
            timed_out: false,
            stdout_truncated,
            stderr_truncated,
            failure_code: Some(ComposerFailureCode::ExitNonzero),
        }
    }

    pub(crate) fn invalid_json(
        dev: bool,
        exit_code: Option<i32>,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        Self {
            status: ComposerStatus::Error,
            lock: ComposerLockStatus::Used,
            dev,
            details: None,
            error: Some("Composer returned invalid JSON for --format=json".to_string()),
            exit_code,
            timed_out: false,
            stdout_truncated,
            stderr_truncated,
            failure_code: Some(ComposerFailureCode::InvalidJson),
        }
    }

    pub(crate) fn passed(
        dev: bool,
        details: Option<Value>,
        exit_code: Option<i32>,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        Self {
            status: ComposerStatus::Passed,
            lock: ComposerLockStatus::Used,
            dev,
            details,
            error: None,
            exit_code,
            timed_out: false,
            stdout_truncated,
            stderr_truncated,
            failure_code: None,
        }
    }

    pub(crate) fn is_satisfied(&self) -> bool {
        matches!(
            self.status,
            ComposerStatus::Passed | ComposerStatus::NotApplicable
        )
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

struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

pub(crate) fn check(
    app: &Path,
    bundle: &PhpBuild,
    composer_bin: Option<&Path>,
    dev: bool,
) -> ComposerReport {
    let app = &*php_path(app);
    let composer_json = app.join("composer.json");
    if !composer_json.is_file() {
        return ComposerReport::not_applicable(dev);
    }

    let lock = app.join("composer.lock");
    if !lock.is_file() {
        return ComposerReport::missing_lock(dev);
    }

    let mut invocation = match resolve_composer(app, bundle, composer_bin) {
        Ok(invocation) => invocation,
        Err((failure_code, error)) => return ComposerReport::error(dev, failure_code, error),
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
            "--lock",
            "--format=json",
        ]
        .map(str::to_owned),
    );
    if !dev {
        invocation.args.push("--no-dev".to_string());
    }

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .and_then(|runtime| runtime.block_on(run_composer(invocation, bundle, app, dev)))
        .map_err(|error| error.to_string());

    match result {
        Ok(result) => result,
        Err(error) => ComposerReport::error(
            dev,
            ComposerFailureCode::SpawnFailed,
            format!("Composer did not run: {error}"),
        ),
    }
}

async fn run_composer(
    invocation: ComposerInvocation,
    bundle: &PhpBuild,
    app: &Path,
    dev: bool,
) -> Result<ComposerReport, std::io::Error> {
    let command = match invocation.program {
        ComposerProgram::BuildPhp => bundle.php_command().map_err(std::io::Error::other)?,
        ComposerProgram::Executable(program) => Command::new(program),
    };

    run_composer_with_timeout(command, invocation.args, app, dev, COMPOSER_TIMEOUT).await
}

async fn run_composer_with_timeout(
    mut command: Command,
    args: Vec<String>,
    app: &Path,
    dev: bool,
    timeout: Duration,
) -> Result<ComposerReport, std::io::Error> {
    // Composer refuses to start without a home. An empty one holds no plugins or settings.
    let home = tempfile::tempdir()?;
    command
        .args(args)
        .current_dir(app)
        .env("COMPOSER_HOME", home.path())
        // Unset, Composer runs git, hg, fossil and svn to guess a version this check never reads.
        .env("COMPOSER_ROOT_VERSION", "1.0.0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.group_spawn()?;
    let stdout = child
        .inner()
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("Composer stdout was not piped"))?;
    let stderr = child
        .inner()
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("Composer stderr was not piped"))?;
    let stdout_task = tokio::spawn(capture_bounded(stdout, COMPOSER_STDOUT_LIMIT));
    let stderr_task = tokio::spawn(capture_bounded(stderr, COMPOSER_STDERR_LIMIT));

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            let _ = child.kill().await;
            let _ = join_capture_tasks(stdout_task, stderr_task).await;
            return Err(error);
        }
        Err(_) => {
            child.kill().await?;
            let captured = join_capture_tasks(stdout_task, stderr_task).await?;
            return Ok(ComposerReport::timed_out(
                dev,
                timeout,
                captured.0.truncated,
                captured.1.truncated,
            ));
        }
    };
    let (stdout, stderr) = join_capture_tasks(stdout_task, stderr_task).await?;
    let details = serde_json::from_slice(&stdout.bytes).ok();
    let stderr_text = String::from_utf8_lossy(&stderr.bytes);
    let exit_code = status.code();

    if !status.success() {
        return Ok(ComposerReport::failed(
            dev,
            details,
            if stderr_text.is_empty() {
                format!("Composer exited with {status}")
            } else {
                stderr_text.into_owned()
            },
            exit_code,
            stdout.truncated,
            stderr.truncated,
        ));
    }

    if details.is_none() {
        return Ok(ComposerReport::invalid_json(
            dev,
            exit_code,
            stdout.truncated,
            stderr.truncated,
        ));
    }

    Ok(ComposerReport::passed(
        dev,
        details,
        exit_code,
        stdout.truncated,
        stderr.truncated,
    ))
}

async fn join_capture_tasks(
    stdout_task: tokio::task::JoinHandle<Result<CapturedOutput, std::io::Error>>,
    stderr_task: tokio::task::JoinHandle<Result<CapturedOutput, std::io::Error>>,
) -> Result<(CapturedOutput, CapturedOutput), std::io::Error> {
    let stdout = stdout_task
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let stderr = stderr_task
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;

    Ok((stdout?, stderr?))
}

async fn capture_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> Result<CapturedOutput, std::io::Error> {
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(bytes.len());
        let keep = remaining.min(read);
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    Ok(CapturedOutput { bytes, truncated })
}

fn resolve_composer(
    app: &Path,
    bundle: &PhpBuild,
    explicit: Option<&Path>,
) -> Result<ComposerInvocation, (ComposerFailureCode, String)> {
    if let Some(path) = explicit {
        let cwd = env::current_dir().map_err(|error| {
            (
                ComposerFailureCode::PathInvalid,
                format!("failed to resolve Composer path: {error}"),
            )
        })?;
        return invocation_for_path(absolute_path(&cwd, path), bundle)
            .map_err(|error| (ComposerFailureCode::PathInvalid, error));
    }

    let local = app.join("composer.phar");
    if local.is_file() {
        return Ok(ComposerInvocation {
            program: ComposerProgram::BuildPhp,
            args: vec![local.to_string_lossy().into_owned()],
        });
    }

    let path = env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .flat_map(|directory| COMPOSER_NAMES.iter().map(move |name| directory.join(name)))
        .find(|path| {
            if cfg!(windows) {
                path.is_file()
            } else {
                is_executable_program(path)
            }
        })
        .ok_or_else(|| {
            (
                ComposerFailureCode::NotFound,
                "Composer was not found on PATH; install Composer or pass --composer PATH"
                    .to_string(),
            )
        })?;
    invocation_for_path(path, bundle).map_err(|error| (ComposerFailureCode::PathInvalid, error))
}

fn invocation_for_path(path: PathBuf, bundle: &PhpBuild) -> Result<ComposerInvocation, String> {
    if !path.is_file() {
        return Err(format!(
            "Composer executable is not a file: {}",
            path.display()
        ));
    }
    let path = dunce::canonicalize(&path).map_err(|error| {
        format!(
            "failed to resolve Composer executable {}: {error}",
            path.display()
        )
    })?;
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
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.extension().is_some_and(|extension| {
            ["exe", "bat", "cmd"]
                .iter()
                .any(|program| extension.eq_ignore_ascii_case(program))
        })
    }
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

fn absolute_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_codes_match_the_serve_contract() {
        assert_eq!(
            ComposerFailureCode::LockMissing.as_str(),
            "composer_lock_missing"
        );
        assert_eq!(ComposerFailureCode::NotFound.as_str(), "composer_not_found");
        assert_eq!(
            ComposerFailureCode::PathInvalid.as_str(),
            "composer_path_invalid"
        );
        assert_eq!(
            ComposerFailureCode::SpawnFailed.as_str(),
            "composer_spawn_failed"
        );
        assert_eq!(
            ComposerFailureCode::ExitNonzero.as_str(),
            "composer_exit_nonzero"
        );
        assert_eq!(ComposerFailureCode::Timeout.as_str(), "composer_timeout");
        assert_eq!(
            ComposerFailureCode::InvalidJson.as_str(),
            "composer_invalid_json"
        );
    }

    #[cfg(unix)]
    fn run_script(script: &str, timeout: Duration) -> ComposerReport {
        let app = tempfile::tempdir().unwrap();
        let args = vec!["-c".to_string(), script.to_string()];

        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(run_composer_with_timeout(
                Command::new("sh"),
                args,
                app.path(),
                false,
                timeout,
            ))
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_composer_reports_the_typed_timeout_code() {
        let report = run_script("sleep 60", Duration::from_millis(20));

        assert_eq!(report.failure_code, Some(ComposerFailureCode::Timeout));
        assert!(report.timed_out);
    }

    #[cfg(unix)]
    #[test]
    fn composer_is_told_a_root_version() {
        let report = run_script(r#"echo "\"$COMPOSER_ROOT_VERSION\"""#, COMPOSER_TIMEOUT);

        assert_eq!(report.details, Some(Value::from("1.0.0")));
    }
}
