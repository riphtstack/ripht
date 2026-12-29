//! The Composer that Ripht carries, and `ripht composer`, which runs it.
//!
//! Its files are in `composer/` in the Ripht home. `ripht setup` writes them, and every command
//! that needs a file writes it when it is missing or changed.
//!
//! On macOS and Linux, Composer takes the place of `ripht`, so the terminal and every signal
//! reach it as they reach any program. On Windows, `ripht` waits for Composer in a job that ends
//! with `ripht`, along with everything Composer started.

use std::ffi::OsString;
#[cfg(windows)]
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(windows)]
use command_group::AsyncCommandGroup;
use ripht::advanced::execution::php_path;
use ripht::composer::Composer;

use super::ComposerFailureCode;
use crate::locations::{home_problem, ripht_home};
use crate::problem::{Problem, ProblemCode};

/// Composer's directory in the Ripht home.
const DIR: &str = "composer";

pub(super) fn phar() -> Result<PathBuf, String> {
    ensure_phar(&ripht_home().map_err(|error| error.to_string())?)
}

/// Returns `composer.phar` in the Ripht home `home`, written first when it is missing or differs.
pub(crate) fn ensure_phar(home: &Path) -> Result<PathBuf, String> {
    let dir = home.join(DIR);
    let dir = php_path(&dir);
    ripht_composer::ensure_phar(&dir).map_err(|error| {
        format!(
            "Ripht couldn't write Composer to '{}': {error}",
            dir.display()
        )
    })
}

/// Writes what `ripht composer` needs in the Ripht home `home` when `program` runs it. On Windows,
/// the installer makes `program` a hard link to `file`; elsewhere both are the same.
pub(crate) fn prepare_for(home: &Path, program: &Path, file: &Path) -> Result<(), Problem> {
    ripht::composer::prepare_for(&home.join(DIR), program, file)
        .map_err(|error| unavailable(format!("Ripht {error}")))
}

pub(crate) fn unavailable(message: String) -> Problem {
    Problem::reported(
        ProblemCode::Library(ComposerFailureCode::Unavailable.as_str()),
        message,
    )
}

/// Runs Composer with `arguments` as they are, and ends with its exit code.
pub(crate) fn execute(arguments: &[OsString]) -> Result<ExitCode, Box<Problem>> {
    let home = ripht_home().map_err(|error| home_problem(&error))?;
    let composer =
        Composer::in_dir(home.join(DIR)).map_err(|error| unavailable(format!("Ripht {error}")))?;
    let mut command = composer.command();
    command.args(arguments);
    #[cfg(windows)]
    let php = PathBuf::from(command.get_program());

    #[cfg(unix)]
    let error = command.exec();
    #[cfg(windows)]
    let error = match wait_for(command) {
        // `ExitCode` holds one byte, and Windows ends a program with 32 bits.
        Ok(code) => std::process::exit(code),
        Err(error) => error,
    };
    let problem = Problem::io(
        ProblemCode::Library(ComposerFailureCode::SpawnFailed.as_str()),
        "Ripht couldn't start Composer.",
        &error,
    );
    #[cfg(windows)]
    let problem = match php.parent() {
        Some(directory) if is_damaged_program(&error) => problem.advice(format!(
            "Delete '{}' and run the command again.",
            directory.display()
        )),
        _ => problem,
    };
    Err(Box::new(problem))
}

/// Whether Windows gave `error` for the contents of a program.
#[cfg(windows)]
fn is_damaged_program(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_BAD_EXE_FORMAT, ERROR_EXE_MACHINE_TYPE_MISMATCH, ERROR_FILE_CORRUPT,
    };

    [
        ERROR_BAD_EXE_FORMAT,
        ERROR_EXE_MACHINE_TYPE_MISMATCH,
        ERROR_FILE_CORRUPT,
    ]
    .into_iter()
    .any(|code| error.raw_os_error() == Some(code.cast_signed()))
}

#[cfg(windows)]
fn wait_for(command: std::process::Command) -> io::Result<i32> {
    super::check_runtime()?.block_on(async {
        let mut signals = super::EndSignals::listen()?;
        let mut composer = tokio::process::Command::from(command)
            .group()
            .kill_on_drop(true)
            .spawn()?;
        let mut stopped = None;
        let status = loop {
            tokio::select! {
                biased;
                // The console sends Ctrl-C to Composer too, which cleans up before it ends.
                stop = signals.next() => stopped = Some(stop),
                status = composer.inner().wait() => break status?,
            }
        };
        // Composer's own code holds only the last byte of the status Windows gives after Ctrl-C.
        if let Some(stop) = stopped
            && !status.success()
        {
            super::end_by(stop);
        }
        Ok(status
            .code()
            .expect("Windows ends every program with a code"))
    })
}
