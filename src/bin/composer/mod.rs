use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use command_group::AsyncCommandGroup;
use ripht_host::RuntimeBundle;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const COMPOSER_TIMEOUT: Duration = Duration::from_secs(60);
const COMPOSER_STDOUT_LIMIT: usize = 64 * 1024;
const COMPOSER_STDERR_LIMIT: usize = 16 * 1024;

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
}

impl ComposerReport {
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
    program: PathBuf,
    args: Vec<String>,
}

struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

pub(crate) fn check(
    app: &Path,
    bundle: &RuntimeBundle,
    composer_bin: Option<&Path>,
    dev: bool,
) -> ComposerReport {
    let composer_json = app.join("composer.json");
    if !composer_json.is_file() {
        return report(
            ComposerStatus::NotApplicable,
            ComposerLockStatus::NotApplicable,
            dev,
        );
    }

    let lock = app.join("composer.lock");
    if !lock.is_file() {
        return ComposerReport {
            status: ComposerStatus::Failed,
            lock: ComposerLockStatus::Missing,
            dev,
            details: None,
            error: Some("composer.lock is required when composer.json exists".to_string()),
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        };
    }

    let mut invocation = match resolve_composer(app, composer_bin, bundle.php_executable()) {
        Ok(invocation) => invocation,
        Err(error) => {
            return ComposerReport {
                status: ComposerStatus::Error,
                lock: ComposerLockStatus::Used,
                dev,
                details: None,
                error: Some(error),
                exit_code: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            };
        }
    };
    invocation
        .args
        .extend(["check-platform-reqs", "--lock", "--format=json"].map(str::to_owned));
    if !dev {
        invocation.args.push("--no-dev".to_string());
    }

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .and_then(|runtime| runtime.block_on(run_composer(invocation, app, dev)))
        .map_err(|error| error.to_string());

    match result {
        Ok(result) => result,
        Err(error) => ComposerReport {
            status: ComposerStatus::Error,
            lock: ComposerLockStatus::Used,
            dev,
            details: None,
            error: Some(format!(
                "failed to execute Composer through the runtime: {error}"
            )),
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        },
    }
}

async fn run_composer(
    invocation: ComposerInvocation,
    app: &Path,
    dev: bool,
) -> Result<ComposerReport, std::io::Error> {
    let mut command = Command::new(invocation.program);
    command
        .args(invocation.args)
        .current_dir(app)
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

    let status = match tokio::time::timeout(COMPOSER_TIMEOUT, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            child.kill().await?;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Ok(ComposerReport {
                status: ComposerStatus::Error,
                lock: ComposerLockStatus::Used,
                dev,
                details: None,
                error: Some("Composer timed out after 60 seconds".to_string()),
                exit_code: None,
                timed_out: true,
                stdout_truncated: false,
                stderr_truncated: false,
            });
        }
    };
    let stdout = stdout_task
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))??;
    let stderr = stderr_task
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))??;
    let details = serde_json::from_slice(&stdout.bytes).ok();
    let stderr_text = bounded_text(&stderr.bytes);
    let exit_code = status.code();

    if !status.success() {
        return Ok(ComposerReport {
            status: ComposerStatus::Failed,
            lock: ComposerLockStatus::Used,
            dev,
            details,
            error: Some(if stderr_text.is_empty() {
                format!("Composer exited with {status}")
            } else {
                stderr_text
            }),
            exit_code,
            timed_out: false,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        });
    }

    if details.is_none() {
        return Ok(ComposerReport {
            status: ComposerStatus::Error,
            lock: ComposerLockStatus::Used,
            dev,
            details: None,
            error: Some("Composer returned invalid JSON for --format=json".to_string()),
            exit_code,
            timed_out: false,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        });
    }

    Ok(ComposerReport {
        status: ComposerStatus::Passed,
        lock: ComposerLockStatus::Used,
        dev,
        details,
        error: None,
        exit_code,
        timed_out: false,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    })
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
    explicit: Option<&Path>,
    php: &Path,
) -> Result<ComposerInvocation, String> {
    if let Some(path) = explicit {
        return invocation_for_path(
            absolute_path(&env::current_dir().map_err(|e| e.to_string())?, path),
            php,
        );
    }

    let local = app.join("composer.phar");
    if local.is_file() {
        return Ok(ComposerInvocation {
            program: php.to_path_buf(),
            args: vec![local.to_string_lossy().into_owned()],
        });
    }

    let path = env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .map(|directory| directory.join("composer"))
        .find(|path| is_executable_file(path))
        .ok_or_else(|| {
            "Composer was not found on PATH; install Composer or pass --composer-bin PATH"
                .to_string()
        })?;
    invocation_for_path(path, php)
}

fn invocation_for_path(path: PathBuf, php: &Path) -> Result<ComposerInvocation, String> {
    if !path.is_file() {
        return Err(format!(
            "Composer executable is not a file: {}",
            path.display()
        ));
    }
    let path = fs::canonicalize(&path).map_err(|error| {
        format!(
            "failed to resolve Composer executable {}: {error}",
            path.display()
        )
    })?;
    if is_executable_file(&path) {
        Ok(ComposerInvocation {
            program: path,
            args: Vec::new(),
        })
    } else {
        Ok(ComposerInvocation {
            program: php.to_path_buf(),
            args: vec![path.to_string_lossy().into_owned()],
        })
    }
}

fn report(status: ComposerStatus, lock: ComposerLockStatus, dev: bool) -> ComposerReport {
    ComposerReport {
        status,
        lock,
        dev,
        details: None,
        error: None,
        exit_code: None,
        timed_out: false,
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn absolute_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn bounded_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}
