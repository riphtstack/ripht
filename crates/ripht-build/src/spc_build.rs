//! Compiling PHP with custom extensions from a pinned `static-php-cli` checkout.
//!
//! This module powers `ripht build craft.yml --spc /path/to/static-php-cli --use`.
//! [`StaticPhpCliSourceBuild::run`] uses Ripht's own non-thread-safe PHP runtime
//! to run `bin/spc craft`, streams compiler output into a log file, optionally
//! enforces Ripht's system-`iconv` overlay, stages the resulting static PHP
//! prefix with its link plan, and exports all third-party license notices.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use processkit::{
    CancellationToken, Command, JobRunner, Outcome, OutputBufferPolicy, ProcessRunner, StdioMode,
};
use ripht_runtime_manifest::{PhpReleaseError, ensure_php_release};
use serde_json::Value;
use thiserror::Error;

use crate::RuntimeRecipe;
use crate::craft::{CraftRenderError, render_craft};
use crate::platform::{StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools};
use crate::spc_source::{StaticPhpCliSource, StaticPhpCliSourceError};
use crate::spc_stage::{
    StagedStaticPhpCliPrefix, StaticPhpCliStageError, stage_static_php_cli_prefix,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const PROBE_LIMIT: usize = 1024 * 1024;

/// Inputs for compiling PHP from a verified `static-php-cli` source checkout.
pub struct StaticPhpCliSourceBuild<'a> {
    /// Validated recipe describing the PHP version, extensions, and SAPIs (`cli` and `embed`).
    pub recipe: &'a RuntimeRecipe,
    /// Verified `static-php-cli` source snapshot at Ripht's pinned commit, with
    /// locked `composer install --no-dev` dependencies.
    pub source: &'a StaticPhpCliSource,
    /// Path to the `ripht` binary used to run `static-php-cli`'s PHP code (`ripht run -n`).
    pub ripht: &'a Path,
    /// Installed build ID to run `static-php-cli` with, or `builtin` for the launcher's own PHP.
    pub php_build: &'a OsStr,
    /// Optional build store directory holding `php_build`.
    pub store: Option<&'a Path>,
    /// Private scratch directory for `craft.yml`, `buildroot/`, `downloads/`, and `source/`.
    pub workspace: &'a Path,
    /// Destination directory for the staged static PHP prefix (must not exist yet).
    pub destination: &'a Path,
    /// New log file where `static-php-cli` stdout and stderr are appended as the build runs.
    pub log: &'a Path,
    /// Optional path to Ripht's system-`iconv` overlay registry so `ext-iconv` links system iconv.
    pub iconv_overlay: Option<&'a Path>,
    /// Native C compiler and platform SDK (on macOS) used when staging the link plan.
    pub tools: &'a StaticPhpCliPlatformTools,
}

impl StaticPhpCliSourceBuild<'_> {
    /// Runs `static-php-cli craft`, stages the resulting static PHP prefix, and
    /// exports license notices into `workspace/provider-licenses`.
    pub async fn run(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<StagedStaticPhpCliPrefix, StaticPhpCliSourceBuildError> {
        let workspace = self.workspace.canonicalize()?;
        let interpreter = self.interpreter(&workspace, cancellation);
        let php = checked_output(
            interpreter
                .clone()
                .args(["-r", "echo PHP_VERSION, PHP_ZTS ? ':zts' : '';"]),
            "check the selected PHP",
        )
        .await?;
        if php.trim().ends_with(":zts") {
            return Err(StaticPhpCliSourceBuildError::ThreadSafePhp);
        }
        ensure_php_release(php.trim())?;

        let spc = self.source.directory().join("bin/spc");
        let mut command = interpreter.clone().arg(&spc);
        let version = checked_output(
            command.clone().arg("--version"),
            "read the static-php-cli version",
        )
        .await?;
        let version = version
            .lines()
            .find_map(|line| line.strip_prefix("StaticPHP "))
            .ok_or(StaticPhpCliSourceBuildError::Version)?;
        let pin = self.source.provider_pin(version)?;

        let log = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(self.log)?;
        if let Some(overlay) = self.iconv_overlay {
            let overlay = overlay.canonicalize()?;
            stream(
                interpreter.args([
                    overlay.join("check.php"),
                    self.source.directory().to_path_buf(),
                ]),
                &log,
                "check the system-iconv overlay",
            )
            .await?;
            command = command.env("SPC_REGISTRIES", overlay.join("spc.registry.yml"));
            ensure_overlay(&command, &workspace).await?;
        }

        let overrides = workspace.join("source-overrides");
        fs::create_dir(&overrides)?;
        let craft = workspace.join("craft.yml");
        let manifest = render_craft(self.recipe, &BTreeMap::new(), &overrides)?;
        fs::write(&craft, manifest)?;
        stream(
            command
                .clone()
                .arg("craft")
                .arg(craft)
                .arg("--no-interaction"),
            &log,
            "build PHP",
        )
        .await?;
        if self.iconv_overlay.is_some() {
            for path in ["lib/libiconv.a", "lib/libcharset.a", "include/iconv.h"] {
                if workspace.join("buildroot").join(path).exists() {
                    return Err(StaticPhpCliSourceBuildError::Overlay(path.to_owned()));
                }
            }
        }
        if cancellation.is_cancelled() {
            return Err(StaticPhpCliSourceBuildError::Canceled);
        }
        let execution = StaticPhpCliPlatformExecution::new(
            Duration::from_secs(60),
            SHUTDOWN_GRACE,
            PROBE_LIMIT,
        )?;
        let staged = stage_static_php_cli_prefix(
            self.recipe,
            &workspace,
            self.destination,
            pin,
            self.tools,
            &execution,
        )
        .await
        .inspect_err(|error| {
            let _ = writeln!(
                &log,
                "[ripht] Couldn't prepare the PHP build for linking. {}",
                crate::build_diagnostic(error)
            );
        })?;
        let artifacts = staged
            .build_lock
            .runtime_artifacts()
            .map(|artifact| artifact.name())
            .collect::<Vec<_>>()
            .join(",");
        stream(
            command
                .args(["dump-license", &artifacts, "--no-interaction", "--dump-dir"])
                .arg(workspace.join("provider-licenses")),
            &log,
            "export PHP build licenses",
        )
        .await?;
        Ok(staged)
    }

    fn interpreter(&self, workspace: &Path, cancellation: &CancellationToken) -> Command {
        let mut command = Command::new(self.ripht)
            .args(["run", "-n"])
            .current_dir(workspace)
            .env("RIPHT_PHP_BUILD", self.php_build)
            .env_remove("RIPHT_CHILD_PROCESS")
            .env_remove("RIPHT_LEASE_FD")
            .timeout_grace(SHUTDOWN_GRACE)
            .cancel_grace(SHUTDOWN_GRACE)
            .cancel_on(cancellation.clone());
        if let Some(store) = self.store {
            command = command.env("RIPHT_BUILD_STORE", store);
        }
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"SPC_")
                || matches!(
                    key.to_str(),
                    Some(
                        "BUILD_ROOT_PATH"
                            | "BUILD_INCLUDE_PATH"
                            | "BUILD_LIB_PATH"
                            | "BUILD_BIN_PATH"
                            | "BUILD_MODULES_PATH"
                            | "DOWNLOAD_PATH"
                            | "SOURCE_PATH"
                            | "PKG_ROOT_PATH"
                            | "EMULATE_PLATFORM"
                    )
                )
            {
                command = command.env_remove(key);
            }
        }
        #[cfg(target_os = "linux")]
        {
            command = command
                .env("SPC_TARGET", "native-native-gnu")
                .env("SPC_TOOLCHAIN", r"StaticPHP\Toolchain\GccNativeToolchain");
        }
        command
    }
}

async fn checked_output(
    command: Command,
    operation: &'static str,
) -> Result<String, StaticPhpCliSourceBuildError> {
    let command = command
        .timeout(PROBE_TIMEOUT)
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(PROBE_LIMIT));
    let result = JobRunner::new().output_bytes(&command).await?;
    if result.outcome() != Outcome::Exited(0) || result.truncated() {
        return Err(StaticPhpCliSourceBuildError::Probe {
            operation,
            detail: result.stderr().to_owned(),
        });
    }
    String::from_utf8(result.stdout().clone()).map_err(|_| StaticPhpCliSourceBuildError::Probe {
        operation,
        detail: "The output was not UTF-8.".to_owned(),
    })
}

async fn stream(
    command: Command,
    log: &File,
    operation: &'static str,
) -> Result<(), StaticPhpCliSourceBuildError> {
    let command = command
        .stdout(StdioMode::Piped)
        .stderr(StdioMode::Piped)
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(PROBE_LIMIT))
        .stdout_raw_tee(tokio::fs::File::from_std(log.try_clone()?))
        .stderr_raw_tee(tokio::fs::File::from_std(log.try_clone()?));
    let outcome = command.start().await?.drain().await?;
    if outcome != Outcome::Exited(0) {
        return Err(StaticPhpCliSourceBuildError::Command { operation, outcome });
    }
    Ok(())
}

async fn ensure_overlay(
    command: &Command,
    workspace: &Path,
) -> Result<(), StaticPhpCliSourceBuildError> {
    for name in ["libaom", "ext-iconv", "libxml2", "xz", "postgresql"] {
        let output = checked_output(
            command
                .clone()
                .args(["dev:info", name, "--json", "--no-interaction"]),
            "check the system-iconv packages",
        )
        .await?;
        let record: Value = serde_json::from_str(&output)
            .map_err(|_| StaticPhpCliSourceBuildError::Overlay(name.to_owned()))?;
        let package = &record["package"];
        let dependencies = ["depends", "depends@unix", "depends@linux", "depends@macos"];
        if record["registry"] != "ripht-system-iconv"
            || dependencies.iter().any(|key| {
                package[*key]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|entry| entry == "libiconv"))
            })
            || (name == "ext-iconv" && package["php-extension"]["arg-type@unix"] != "with")
        {
            return Err(StaticPhpCliSourceBuildError::Overlay(name.to_owned()));
        }
    }
    for library in ["libxml2", "sqlite"] {
        let stage_file = workspace.join(format!("{library}-stages.json"));
        checked_output(
            command
                .clone()
                .args(["dev:dump-stages", library])
                .arg(&stage_file)
                .arg("--no-interaction"),
            "check the PHP build classes",
        )
        .await?;
        let stages: Value = serde_json::from_slice(&fs::read(stage_file)?)
            .map_err(|_| StaticPhpCliSourceBuildError::Overlay(library.to_owned()))?;
        if stages[library]["stages"]["build"]["class"] != format!(r"Ripht\SpcOverlay\{library}") {
            return Err(StaticPhpCliSourceBuildError::Overlay(library.to_owned()));
        }
    }
    Ok(())
}

/// Errors returned when a `static-php-cli` source build fails before completion.
#[derive(Debug, Error)]
pub enum StaticPhpCliSourceBuildError {
    /// Ripht could not create or read build files.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The interpreter's PHP is below the supported floor.
    #[error(transparent)]
    Php(#[from] PhpReleaseError),
    /// The interpreter is a thread-safe PHP build.
    #[error("Choose a non-thread-safe PHP build to run static-php-cli.")]
    ThreadSafePhp,
    /// The verified checkout did not report a static-php-cli version.
    #[error("Couldn't read the static-php-cli version.")]
    Version,
    /// The source provenance cannot be recorded.
    #[error(transparent)]
    Source(#[from] StaticPhpCliSourceError),
    /// A static-php-cli subprocess could not run or was canceled.
    #[error(transparent)]
    Process(#[from] processkit::Error),
    /// Ripht received a cancellation before staging the prefix.
    #[error("PHP build canceled.")]
    Canceled,
    /// A short command could not return the required information.
    #[error("Couldn't {operation}. {detail}")]
    Probe {
        /// Work the command was performing.
        operation: &'static str,
        /// The subprocess diagnostic.
        detail: String,
    },
    /// A build command did not exit successfully.
    #[error("Couldn't {operation}.")]
    Command {
        /// Work the command was performing.
        operation: &'static str,
        /// Exit, signal, or timeout reported by the process runner.
        outcome: Outcome,
    },
    /// static-php-cli did not use the expected system-iconv package or library.
    #[error("The system-iconv overlay did not apply to '{0}'.")]
    Overlay(String),
    /// The recipe could not be written as a static-php-cli craft file.
    #[error(transparent)]
    Recipe(#[from] CraftRenderError),
    /// Staging execution settings are invalid.
    #[error(transparent)]
    Platform(#[from] crate::platform::StaticPhpCliPlatformError),
    /// static-php-cli output could not be staged.
    #[error(transparent)]
    Stage(#[from] StaticPhpCliStageError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Instant, sleep, timeout};

    #[tokio::test]
    async fn streams_output_while_the_process_group_is_running() {
        let directory = tempfile::tempdir().unwrap();
        let log_path = directory.path().join("build.log");
        let log = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        let cancel = CancellationToken::new();
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf 'ready\n'; printf 'stderr\n' >&2; sleep 20 & wait"#,
            ])
            .cancel_on(cancel.clone())
            .cancel_grace(Duration::from_millis(200));

        let runner = tokio::spawn(async move { stream(child, &log, "run the fixture").await });
        let deadline = Instant::now() + Duration::from_secs(5);
        let output = loop {
            let output = fs::read_to_string(&log_path).unwrap();
            if output.contains("ready") && output.contains("stderr") {
                break output;
            }
            if Instant::now() > deadline {
                cancel.cancel();
                panic!("build output did not appear in the log");
            }
            sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(output.lines().count(), 2);
        cancel.cancel();
        let error = timeout(Duration::from_secs(3), runner)
            .await
            .expect("the build process group did not stop")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(error, StaticPhpCliSourceBuildError::Process(error) if error.is_cancelled())
        );
    }
}
