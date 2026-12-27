//! `ripht spc`: locates and invokes an installed static-php-cli 3.x executable
//! on macOS and Linux.
//!
//! Intercepts `ripht spc ...` before clap processes flags so every argument
//! (including `--help` and `--`) is passed straight through to `spc`. Searches
//! `RIPHT_SPC`, `[spc] path` in `$RIPHT_HOME/config.toml`, `spc` on `PATH`,
//! and `$RIPHT_HOME/tools/static-php-cli`, verifying that the binary reports
//! version 3.x before `exec`ing it.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{self, Path, PathBuf};
use std::process::{self, ExitCode};
use std::time::Duration;

use clap::Parser;
use processkit::{Command, JobRunner, Outcome, OutputBufferPolicy, ProcessResult, ProcessRunner};
use toml_edit::DocumentMut;

use crate::locations::ripht_home;
use crate::problem::{Problem, Source};
use crate::{Cli, CommandKind};

const INSTALL: &str = "Install static-php-cli 3.x, which builds PHP, and put spc on PATH or set RIPHT_SPC to its executable.";

// Clap interprets flags and removes `--`. SPC receives the original suffix.
pub(super) fn arguments(arguments: &[OsString]) -> Option<&[OsString]> {
    if crate::run::named_php(arguments.first()?) {
        return None;
    }
    for (index, argument) in arguments.iter().enumerate().skip(1).take(3) {
        if argument == "spc"
            && let Ok(Cli {
                command: CommandKind::Spc,
                ..
            }) = Cli::try_parse_from(&arguments[..=index])
        {
            return Some(&arguments[index + 1..]);
        }
    }
    None
}

pub(super) fn execute(arguments: &[OsString]) -> Result<ExitCode, Box<Problem>> {
    let program = executable()?;
    require_version(&program)?;

    let error = process::Command::new(&program).args(arguments).exec();
    Err(Box::new(
        start_problem(&program).external(Source::Os, error),
    ))
}

pub(crate) fn executable() -> Result<PathBuf, Box<Problem>> {
    if let Some(value) = env::var_os("RIPHT_SPC").filter(|value| !value.is_empty()) {
        return path::absolute(Path::new(&value)).map_err(|error| {
            Box::new(start_problem(Path::new(&value)).external(Source::Os, error))
        });
    }

    let home = ripht_home().map_err(|error| {
        Problem::from_os(
            "spc_home_unavailable",
            "Ripht couldn't find its home folder.",
            &error,
        )
    })?;
    if let Some(home) = &home
        && let Some(program) = configured_path(home)?
    {
        return Ok(program);
    }
    if let Some(paths) = env::var_os("PATH")
        && let Some(program) = env::split_paths(&paths)
            .map(|directory| directory.join("spc"))
            .find(|path| is_executable(path))
    {
        return path::absolute(&program)
            .map_err(|error| Box::new(start_problem(&program).external(Source::Os, error)));
    }
    if let Some(home) = home {
        let program = home.join("tools/static-php-cli");
        if is_executable(&program) {
            return Ok(program);
        }
    }

    Err(Box::new(
        Problem::reported(
            "spc_not_found",
            format!("Ripht couldn't find spc. {INSTALL}"),
        )
        .next(["ripht", "help", "spc"]),
    ))
}

fn configured_path(home: &Path) -> Result<Option<PathBuf>, Box<Problem>> {
    const SETTINGS_LIMIT: usize = 256 * 1024;
    let path = home.join("config.toml");
    let problem = |message: &str| {
        Problem::reported(
            "spc_config_invalid",
            format!("{message} Check '{}'.", path.display()),
        )
    };
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Box::new(
                problem("Ripht couldn't read your settings.").external(Source::Os, error),
            ));
        }
    };
    let mut contents = String::new();
    file.take((SETTINGS_LIMIT + 1) as u64)
        .read_to_string(&mut contents)
        .map_err(|error| {
            Box::new(problem("Ripht couldn't read your settings.").external(Source::Os, error))
        })?;
    if contents.len() > SETTINGS_LIMIT {
        return Err(Box::new(problem("Your Ripht settings file is too large.")));
    }
    let settings = contents.parse::<DocumentMut>().map_err(|error| {
        Box::new(problem("Your Ripht settings contain invalid TOML.").debug(error))
    })?;
    let Some(section) = settings.get("spc") else {
        return Ok(None);
    };
    let section = section
        .as_table_like()
        .ok_or_else(|| Box::new(problem("Put the static-php-cli settings in a [spc] table.")))?;
    let Some(value) = section.get("path") else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Box::new(problem(
                "Set spc.path to the path of the static-php-cli executable.",
            ))
        })?;
    Ok(Some(home.join(value)))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn require_version(program: &Path) -> Result<(), Box<Problem>> {
    let output = version_output(program, Duration::from_secs(10))?;
    if output.outcome() != Outcome::Exited(0) || output.truncated() {
        let mut problem = Problem::reported(
            "spc_version_unavailable",
            format!("Ripht couldn't check the version of spc at '{}'. Run that executable with --version. {INSTALL}", program.display()),
        )
        .debug(format!("{:?}", output.outcome()));
        if !output.stderr().is_empty() {
            problem = problem.external(Source::Spc, output.stderr());
        }
        return Err(Box::new(problem));
    }

    let stdout = String::from_utf8_lossy(output.stdout());
    let version = version_from_output(&stdout);
    if version.is_some_and(supported_version) {
        return Ok(());
    }

    let found = version
        .or_else(|| stdout.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("no version");
    Err(Box::new(
        Problem::reported(
            "spc_version_unsupported",
            format!(
                "Ripht needs static-php-cli 3.x. The executable at '{}' reported '{}'. {INSTALL}",
                program.display(),
                found.escape_default()
            ),
        )
        .next(["ripht", "help", "spc"]),
    ))
}

pub(crate) fn installed_version(program: &Path) -> Option<String> {
    if !is_executable(program) {
        return None;
    }
    let output = version_output(program, Duration::from_secs(10)).ok()?;
    if output.outcome() == Outcome::Exited(0) && !output.truncated() {
        return version_from_output(&String::from_utf8_lossy(output.stdout())).map(str::to_owned);
    }
    None
}

fn version_output(
    program: &Path,
    timeout: Duration,
) -> Result<ProcessResult<Vec<u8>>, Box<Problem>> {
    let command = Command::new(program)
        .arg("--version")
        .timeout(timeout)
        .timeout_grace(Duration::from_secs(1))
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(4096));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Box::new(start_problem(program).external(Source::Os, error)))?;
    runtime
        .block_on(JobRunner::new().output_bytes(&command))
        .map_err(|error| Box::new(start_problem(program).external(Source::Os, error)))
}

fn version_from_output(stdout: &str) -> Option<&str> {
    stdout.lines().find_map(|line| {
        let (name, version) = line.trim().split_once(' ')?;
        matches!(name, "StaticPHP" | "static-php-cli" | "spc").then(|| version.trim())
    })
}

fn supported_version(version: &str) -> bool {
    let release = version.split(['-', '+']).next().unwrap_or("");
    let mut parts = release.split('.');
    parts.next() == Some("3")
        && parts.next().is_some_and(release_number)
        && parts.next().is_none_or(release_number)
        && parts.next().is_none()
}

fn release_number(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
}

fn start_problem(program: &Path) -> Problem {
    Problem::reported(
        "spc_start_failed",
        format!(
            "Ripht couldn't start spc at '{}'. {INSTALL}",
            program.display()
        ),
    )
    .next(["ripht", "help", "spc"])
}
